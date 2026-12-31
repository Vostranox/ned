// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Always answer server requests, even for unsupported methods, or the server can stall.

use std::sync::{Arc, Weak};

use futures_util::FutureExt;
use futures_util::future::{self, BoxFuture};
use lsp_types::{
    ApplyWorkspaceEditParams, ApplyWorkspaceEditResponse, ConfigurationParams, LogMessageParams,
    MessageActionItem, OptionalVersionedTextDocumentIdentifier, ProgressParams, PublishDiagnosticsParams,
    Range, Registration, RegistrationParams, ShowDocumentParams, ShowDocumentResult, ShowMessageParams,
    ShowMessageRequestParams, Unregistration, UnregistrationParams, WorkDoneProgressCreateParams,
    WorkspaceFolder,
};
use ned_base::{CancelToken, ErrorKind};
use ned_rpc::{Incoming, Notification, Offload, Peer, RawJson, Reply, Request, RpcError};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::log::LogKind;
use crate::progress::Progress;
use crate::server::{Server, ServerHandle, ServerStatus};

/// Called on services tasks, including the connection reader. Send work to the core
/// through a channel and return immediately.
pub trait ClientDelegate: Send + Sync + 'static {
    fn event(&self, server: &ServerHandle, event: ServerEvent) {
        let _ = (server, event);
    }

    fn show_message_request(
        &self,
        server: &ServerHandle,
        params: ShowMessageRequestParams,
    ) -> BoxFuture<'static, Option<MessageActionItem>> {
        let _ = (server, params);
        Box::pin(future::ready(None))
    }

    fn apply_edit(
        &self,
        server: &ServerHandle,
        params: ApplyWorkspaceEditParams,
    ) -> BoxFuture<'static, ApplyWorkspaceEditResponse> {
        let _ = (server, params);
        Box::pin(future::ready(ApplyWorkspaceEditResponse {
            applied: false,
            failure_reason: Some("the client applies no edits".to_owned()),
            failed_change: None,
        }))
    }

    fn show_document(
        &self,
        server: &ServerHandle,
        params: ShowDocumentParams,
    ) -> BoxFuture<'static, ShowDocumentResult> {
        let _ = (server, params);
        Box::pin(future::ready(ShowDocumentResult { success: false }))
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct NoDelegate;

impl ClientDelegate for NoDelegate {}

#[derive(Clone, Debug)]
pub enum ServerEvent {
    /// Reopen documents on each transition to running, even after a restart.
    Status(ServerStatus),
    Diagnostics(PublishDiagnosticsParams),
    InactiveRegions(InactiveRegionsParams),
    Message(ShowMessageParams),
    Log(LogMessageParams),
    Progress(Progress),
    Registered(Vec<Registration>),
    Unregistered(Vec<Unregistration>),
    /// A `workspace/<feature>/refresh` request: what the editor shows from that feature is stale.
    Refresh(String),
    Notification {
        method: String,
        params: Option<RawJson>,
    },
}

/// Lines clangd's preprocessor skipped, reported after each build.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InactiveRegionsParams {
    /// clangd 22 omits the version and uses the last text sent.
    pub text_document: OptionalVersionedTextDocumentIdentifier,
    /// Ranges exclude the directives themselves.
    pub regions: Vec<Range>,
}

/// A stale connection must never update its replacement's state or reach the editor.
pub(crate) struct Handler {
    server: Weak<Server>,
    generation: u64,
}

impl Handler {
    pub(crate) fn new(server: &Arc<Server>, generation: u64) -> Self {
        Self {
            server: Arc::downgrade(server),
            generation,
        }
    }

    fn current(&self) -> Option<Arc<Server>> {
        self.server
            .upgrade()
            .filter(|server| server.is_current(self.generation))
    }
}

/// Decoding may yield to the CPU pool. Check the connection again when committing
/// the result, and never hold the delivery lock while awaiting the delegate.
fn deliver<T>(server: &ServerHandle, generation: u64, f: impl FnOnce() -> T) -> Result<T, RpcError> {
    let _delivery = server.0.delivery.read();
    if !server.0.is_current(generation) {
        return Err(RpcError::new(ErrorKind::Cancelled, "the connection ended"));
    }
    Ok(f())
}

impl Incoming for Handler {
    fn request(&self, peer: &Peer, request: Request, cancel: CancelToken) -> BoxFuture<'static, Reply> {
        let Some(server) = self.current() else {
            let ended = RpcError::new(ErrorKind::Cancelled, "the connection ended");
            return Box::pin(future::ready(Err(ended)));
        };
        server.log_message(LogKind::Received, &request.method, request.params.as_ref());
        let handle = ServerHandle(server);
        let offload = peer.offload().clone();
        let generation = self.generation;
        async move {
            let method = request.method.clone();
            let reply = answer(&handle, generation, request, &offload, &cancel).await;
            let outcome = match &reply {
                Ok(_) => format!("answered {method}"),
                Err(error) => format!("answered {method} with an error: {error}"),
            };
            handle.0.log_message(LogKind::Sent, &outcome, reply.as_ref().ok());
            reply
        }
        .boxed()
    }

    fn notification(&self, peer: &Peer, notification: Notification) -> BoxFuture<'static, ()> {
        let Some(server) = self.current() else {
            return Box::pin(future::ready(()));
        };
        server.log_message(
            LogKind::Received,
            &notification.method,
            notification.params.as_ref(),
        );
        let handle = ServerHandle(server);
        let offload = peer.offload().clone();
        let generation = self.generation;
        async move { told(&handle, generation, notification, &offload).await }.boxed()
    }
}

async fn answer(
    server: &ServerHandle,
    generation: u64,
    request: Request,
    offload: &Offload,
    cancel: &CancelToken,
) -> Reply {
    let delegate = Arc::clone(&server.0.cx.delegate);
    match request.method.as_str() {
        "workspace/configuration" => {
            let params: ConfigurationParams = offload.params(request.params, cancel).await?;
            let spec = server.spec();
            let settings: Vec<_> = params
                .items
                .iter()
                .map(|item| spec.setting(item.section.as_deref()))
                .collect();
            encode(&settings)
        }
        "client/registerCapability" => {
            let params: RegistrationParams = offload.params(request.params, cancel).await?;
            if params
                .registrations
                .iter()
                .any(|r| r.method == "workspace/didChangeWatchedFiles")
            {
                return Err(RpcError::invalid_params(
                    "workspace/didChangeWatchedFiles is unsupported",
                ));
            }
            let registrations = params.registrations.clone();
            deliver(server, generation, || {
                server.0.registrations.lock().extend(registrations);
                server.0.tell(ServerEvent::Registered(params.registrations));
            })?;
            Ok(RawJson::null())
        }
        "client/unregisterCapability" => {
            let params: UnregistrationParams = offload.params(request.params, cancel).await?;
            deliver(server, generation, || {
                let retired: Vec<_> = server
                    .0
                    .registrations
                    .lock()
                    .extract_if(.., |known| {
                        params.unregisterations.iter().any(|gone| gone.id == known.id)
                    })
                    .collect();
                drop(retired);
                server.0.tell(ServerEvent::Unregistered(params.unregisterations));
            })?;
            Ok(RawJson::null())
        }
        "window/workDoneProgress/create" => {
            let params: WorkDoneProgressCreateParams = offload.params(request.params, cancel).await?;
            deliver(server, generation, || {
                server.0.progress.create(params.token);
            })?;
            Ok(RawJson::null())
        }
        "workspace/workspaceFolders" => {
            let folders: Vec<WorkspaceFolder> = server
                .root_uri()
                .map(|uri| WorkspaceFolder {
                    uri: uri.to_lsp(),
                    name: server.0.folder_name(),
                })
                .into_iter()
                .collect();
            encode(&folders)
        }
        "window/showMessageRequest" => {
            let params = offload.params(request.params, cancel).await?;
            encode(
                &deliver(server, generation, || {
                    delegate.show_message_request(server, params)
                })?
                .await,
            )
        }
        "workspace/applyEdit" => {
            let params = offload.params(request.params, cancel).await?;
            encode(&deliver(server, generation, || delegate.apply_edit(server, params))?.await)
        }
        "window/showDocument" => {
            let params = offload.params(request.params, cancel).await?;
            encode(&deliver(server, generation, || delegate.show_document(server, params))?.await)
        }
        method if method.starts_with("workspace/") && method.ends_with("/refresh") => {
            deliver(server, generation, || {
                server.0.tell(ServerEvent::Refresh(method.to_owned()));
            })?;
            Ok(RawJson::null())
        }
        method => Err(RpcError::method_not_found(method)),
    }
}

async fn told(server: &ServerHandle, generation: u64, notification: Notification, offload: &Offload) {
    let never = CancelToken::never();
    let event = match notification.method.as_str() {
        "$/progress" => {
            if let Some(params) = decode::<ProgressParams>(notification.params, offload, &never).await {
                let _ = deliver(server, generation, || {
                    if let Some(item) = server.0.progress.update(params) {
                        server.0.tell(ServerEvent::Progress(item));
                    }
                });
            }
            return;
        }
        "window/logMessage" => decode(notification.params, offload, &never)
            .await
            .map(ServerEvent::Log),
        "window/showMessage" => decode(notification.params, offload, &never)
            .await
            .map(ServerEvent::Message),
        "textDocument/publishDiagnostics" => decode(notification.params, offload, &never)
            .await
            .map(ServerEvent::Diagnostics),
        "textDocument/inactiveRegions" => decode(notification.params, offload, &never)
            .await
            .map(ServerEvent::InactiveRegions),
        // Logged above, nothing more to do.
        "telemetry/event" | "$/logTrace" => None,
        _ => Some(ServerEvent::Notification {
            method: notification.method,
            params: notification.params,
        }),
    };
    if let Some(event) = event {
        let _ = deliver(server, generation, || server.0.tell(event));
    }
}

async fn decode<T>(params: Option<RawJson>, offload: &Offload, cancel: &CancelToken) -> Option<T>
where
    T: DeserializeOwned + Send + 'static,
{
    match offload.params(params, cancel).await {
        Ok(value) => Some(value),
        Err(error) => {
            tracing::debug!(target: "ned_lsp", %error, "a notification's parameters do not fit");
            None
        }
    }
}

fn encode<T: Serialize + ?Sized>(value: &T) -> Reply {
    RawJson::encode(value).map_err(RpcError::internal)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use futures_util::stream;
    use ned_base::{CpuPool, PoolConfig};
    use ned_proc::Jobs;
    use ned_rpc::{Dialect, Frame, FrameError, FrameWrite, Id, Limits, PeerConfig};
    use parking_lot::Mutex;
    use serde_json::json;
    use tokio_util::bytes::Bytes;

    use super::*;
    use crate::registry::ServerSpec;
    use crate::server::{Context, Timeouts};

    #[derive(Default)]
    struct Recorder(Mutex<Vec<ServerEvent>>);

    impl ClientDelegate for Recorder {
        fn event(&self, _server: &ServerHandle, event: ServerEvent) {
            self.0.lock().push(event);
        }
    }

    struct Discard;

    impl FrameWrite for Discard {
        async fn write_frame(&mut self, _frame: &Frame) -> Result<(), FrameError> {
            Ok(())
        }

        async fn flush(&mut self) -> Result<(), FrameError> {
            Ok(())
        }

        async fn shutdown(&mut self) -> Result<(), FrameError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn retirement_between_dispatch_and_poll_rejects_stale_updates() {
        let recorder = Arc::new(Recorder::default());
        let cx = Context {
            rt: tokio::runtime::Handle::current(),
            jobs: Jobs::null(),
            cpu: CpuPool::new(PoolConfig::small()),
            delegate: Arc::clone(&recorder) as Arc<dyn ClientDelegate>,
            timeouts: Timeouts::default(),
            request_ms: 3000.into(),
        };
        let spec = Arc::new(ServerSpec::new("fake"));
        let server = ServerHandle::new(1, spec, PathBuf::from("/src"), Arc::new(cx));
        server.0.state.lock().generation = 2;
        let config = PeerConfig::new("test", Dialect::LSP, Limits::LSP);
        let reader = stream::pending::<Result<Bytes, FrameError>>();
        let current = Handler::new(&server.0, 2);
        let peer = Peer::start(
            &tokio::runtime::Handle::current(),
            config,
            reader,
            Discard,
            Handler::new(&server.0, 2),
        );
        let registration = current.request(
            &peer,
            Request {
                id: Id::Int(42),
                method: "client/registerCapability".into(),
                params: Some(RawJson::encode(&json!({"registrations":[{"id":"old","method":"x"}]})).unwrap()),
            },
            CancelToken::never(),
        );
        let progress = current.notification(
            &peer,
            Notification {
                method: "$/progress".into(),
                params: Some(
                    RawJson::encode(&json!({"token":1,"value":{"kind":"begin","title":"old"}})).unwrap(),
                ),
            },
        );
        let message = current.notification(
            &peer,
            Notification {
                method: "window/showMessage".into(),
                params: Some(RawJson::encode(&json!({"type":3,"message":"old"})).unwrap()),
            },
        );
        server.0.end(2);
        assert!(registration.await.is_err());
        progress.await;
        message.await;
        assert!(server.registrations().is_empty());
        assert!(!server.working());
        assert!(recorder.0.lock().is_empty());
    }
}
