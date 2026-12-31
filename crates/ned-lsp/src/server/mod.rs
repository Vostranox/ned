// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Buffers with the same root and configuration share a [`ServerHandle`].
//! Requests follow earlier notifications so a flushed `didChange` reaches the server first.

mod connect;
mod outgoing;
mod transport;

use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use futures_util::FutureExt;
use lsp_types::notification::Notification;
use lsp_types::request::{ExecuteCommand, Request};
use lsp_types::{
    DidCloseTextDocumentParams, Registration, ServerCapabilities, ServerInfo, TextDocumentIdentifier,
};
use ned_base::{CancelToken, CpuPool, ErrorKind};
use ned_proc::{JobHandle, Jobs};
use ned_rpc::{Peer, PeerError, RawJson};
use ned_text::Text;
use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use tokio::runtime::Handle;
use tokio::sync::{oneshot, watch};
use tokio::time::Instant;

use self::outgoing::{Message, Outbound, Outgoing, Push};
use crate::encoding::PositionEncoding;
use crate::error::LspError;
use crate::handlers::{ClientDelegate, ServerEvent};
use crate::log::{LogEntry, LogKind, LogRing};
use crate::progress::{CurrentWork, Progress, ProgressTable};
use crate::registry::ServerSpec;
use crate::requests::Shaped;
use crate::sync::{DidOpen, DocSync, SyncBatch, SyncKind};
use crate::uri::Uri;

/// Treat unknown sizes as large to force encoding on the CPU pool.
const UNKNOWN_SIZE: usize = usize::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ServerPhase {
    Starting,
    Initializing,
    Running,
    Restarting,
    ShuttingDown,
    Stopped,
    /// After retries run out, only an explicit restart can recover the server.
    Failed,
}

impl ServerPhase {
    /// No supervisor runs while the server is down.
    pub fn is_down(self) -> bool {
        matches!(self, ServerPhase::Stopped | ServerPhase::Failed)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ServerStatus {
    pub phase: ServerPhase,
    /// Reopen documents whenever the connection generation changes.
    pub generation: u64,
    pub encoding: Option<PositionEncoding>,
    /// `None` until negotiation. See [`ServerHandle::doc_sync`] for the startup default.
    pub sync: Option<SyncKind>,
    pub error: Option<LspError>,
    pub restarts: u32,
    /// The restart request this connection answers (zero at first start).
    pub restart_request: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timeouts {
    pub connect: Duration,
    /// Minimum lifetime for retrying protocol failures and delay before
    /// [`ensure`](crate::LspService::ensure) retries a startup failure.
    pub reconnect_after: Duration,
    /// Applies separately to `shutdown` and `exit`, before waiting for process exit.
    pub shutdown: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(30),
            reconnect_after: Duration::from_secs(3),
            shutdown: Duration::from_secs(3),
        }
    }
}

pub(crate) struct Context {
    pub(crate) rt: Handle,
    pub(crate) jobs: Jobs,
    pub(crate) cpu: CpuPool,
    pub(crate) delegate: Arc<dyn ClientDelegate>,
    pub(crate) timeouts: Timeouts,
    pub(crate) request_ms: AtomicU64,
}

pub(crate) struct Connection {
    pub(crate) generation: u64,
    pub(crate) peer: Peer,
    pub(crate) job: JobHandle,
    pub(crate) capabilities: Arc<ServerCapabilities>,
    pub(crate) info: Option<ServerInfo>,
    pub(crate) encoding: PositionEncoding,
    pub(crate) sync: SyncKind,
    pub(crate) started: Instant,
}

impl Connection {
    fn wants_save_text(&self) -> bool {
        use lsp_types::{TextDocumentSyncCapability, TextDocumentSyncSaveOptions};
        matches!(
            &self.capabilities.text_document_sync,
            Some(TextDocumentSyncCapability::Options(options))
                if matches!(&options.save, Some(TextDocumentSyncSaveOptions::SaveOptions(save))
                    if save.include_text == Some(true))
        )
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Control {
    pub(crate) stop: bool,
    pub(crate) restart_request: u64,
}

#[derive(Default)]
pub(crate) struct State {
    pub(crate) conn: Option<Arc<Connection>>,
    /// Includes the next connection while detached.
    pub(crate) generation: u64,
    /// Last queued text of each open document, for ranged whole-document edits.
    pub(crate) open: FxHashMap<Uri, Text>,
    /// Update this and the phase under one lock so a restart sees whether to start a supervisor.
    pub(crate) supervised: bool,
    /// A kill timed out. A later start must first confirm the old process is gone.
    pub(crate) pending_exit: Option<futures_util::future::BoxFuture<'static, ned_proc::ExitStatus>>,
    /// When the server last went down, absent once automatic retries are exhausted.
    pub(crate) down_at: Option<Instant>,
    pub(crate) ended: Option<CancelToken>,
}

pub(crate) struct Server {
    pub(crate) id: u64,
    pub(crate) spec: Arc<ServerSpec>,
    pub(crate) root: PathBuf,
    pub(crate) root_uri: Option<Uri>,
    pub(crate) cx: Arc<Context>,
    /// A decoded handler commits its updates and hands them to the delegate before retirement.
    pub(crate) delivery: parking_lot::RwLock<()>,
    pub(crate) state: Mutex<State>,
    pub(crate) status: watch::Sender<ServerStatus>,
    pub(crate) control: watch::Sender<Control>,
    outline: AtomicBool,
    pub(crate) outgoing: Outgoing,
    pub(crate) log: Mutex<LogRing>,
    pub(crate) progress: ProgressTable,
    pub(crate) registrations: Mutex<Vec<Registration>>,
}

/// Dropping all handles leaves the server running. Use [`ServerHandle::shutdown`] to stop it.
#[derive(Clone)]
pub struct ServerHandle(pub(crate) Arc<Server>);

/// The server's single opportunistic outline request, including document preparation.
pub struct OutlinePermit {
    server: ServerHandle,
}

impl Drop for OutlinePermit {
    fn drop(&mut self) {
        self.server.0.outline.store(false, Ordering::Release);
    }
}

impl ServerHandle {
    pub(crate) fn new(id: u64, spec: Arc<ServerSpec>, root: PathBuf, cx: Arc<Context>) -> Self {
        let status = ServerStatus {
            phase: ServerPhase::Starting,
            generation: 1,
            encoding: None,
            sync: None,
            error: None,
            restarts: 0,
            restart_request: 0,
        };
        Self(Arc::new(Server {
            id,
            root_uri: Uri::from_file_path(&root).ok(),
            spec,
            root,
            cx,
            delivery: parking_lot::RwLock::default(),
            state: Mutex::new(State {
                generation: 1,
                ..State::default()
            }),
            status: watch::Sender::new(status),
            control: watch::Sender::new(Control::default()),
            outline: AtomicBool::default(),
            outgoing: Outgoing::default(),
            log: Mutex::default(),
            progress: ProgressTable::default(),
            registrations: Mutex::default(),
        }))
    }

    /// Publish `Restarting` before spawning so requests wait for the new connection.
    pub(crate) fn supervise(&self) {
        let mut state = self.0.state.lock();
        if state.supervised {
            return;
        }
        if let Some(exit) = &mut state.pending_exit {
            if exit.now_or_never().is_none() {
                return;
            }
            state.pending_exit = None;
        }
        state.supervised = true;
        // The supervisor reports the new count with its next status on the services runtime.
        // Avoid a separate `Restarting` event on the caller's thread.
        self.0.status.send_if_modified(|status| {
            let down = status.phase.is_down();
            if down {
                status.phase = ServerPhase::Restarting;
                status.restarts += 1;
            }
            down
        });
        drop(state);
        self.0.cx.rt.spawn(connect::supervise(Arc::clone(&self.0)));
    }

    /// The server's number, unique within its service.
    pub fn id(&self) -> u64 {
        self.0.id
    }

    pub fn name(&self) -> &str {
        &self.0.spec.name
    }

    pub fn spec(&self) -> &Arc<ServerSpec> {
        &self.0.spec
    }

    pub fn root(&self) -> &Path {
        &self.0.root
    }

    pub fn root_uri(&self) -> Option<&Uri> {
        self.0.root_uri.as_ref()
    }

    pub fn phase(&self) -> ServerPhase {
        self.0.status.borrow().phase
    }

    pub fn status(&self) -> ServerStatus {
        self.0.status.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<ServerStatus> {
        self.0.status.subscribe()
    }

    /// Check this token before applying edits so a retired connection cannot change a buffer.
    pub fn connection_ended(&self) -> CancelToken {
        let mut state = self.0.state.lock();
        state.ended.get_or_insert_with(CancelToken::detached).clone()
    }

    pub fn capabilities(&self) -> Option<Arc<ServerCapabilities>> {
        self.0.connection().map(|conn| Arc::clone(&conn.capabilities))
    }

    pub fn server_info(&self) -> Option<ServerInfo> {
        self.0.connection().and_then(|conn| conn.info.clone())
    }

    pub fn encoding(&self) -> Option<PositionEncoding> {
        self.0.connection().map(|conn| conn.encoding)
    }

    pub fn registrations(&self) -> Vec<Registration> {
        self.0.registrations.lock().clone()
    }

    pub fn progress(&self) -> Vec<Progress> {
        self.0.progress.active()
    }

    /// Whether the server reports unfinished work, independent of client requests.
    pub fn working(&self) -> bool {
        self.0.progress.busy()
    }

    /// Indexing takes precedence over other work.
    pub fn current_work(&self) -> Option<CurrentWork> {
        self.0.progress.current()
    }

    /// Whether an opportunistic request would compete with outstanding calls or reported work.
    pub fn busy(&self) -> bool {
        self.0.outline.load(Ordering::Acquire)
            || self.0.connection().is_none_or(|conn| conn.peer.waiting() != 0)
            || self.working()
    }

    /// Reserve before preparing the document so two callers cannot start outlines together.
    pub fn try_outline(&self) -> Option<OutlinePermit> {
        if self.busy() || self.0.outline.swap(true, Ordering::AcqRel) {
            return None;
        }
        Some(OutlinePermit { server: self.clone() })
    }

    /// Include the flush in the timeout because the server may stop reading before the request is sent.
    async fn bounded<T>(&self, call: impl Future<Output = Result<T, LspError>>) -> Result<T, LspError> {
        let ms = self.0.cx.request_ms.load(Ordering::Relaxed);
        tokio::time::timeout(Duration::from_millis(ms), call)
            .await
            .unwrap_or_else(|_| {
                Err(LspError::Timeout {
                    server: Arc::clone(&self.0.spec.name),
                })
            })
    }

    /// A server command can take a long time or wait for the user to confirm an edit.
    async fn wait_for_reply<T>(
        &self,
        method: &str,
        call: impl Future<Output = Result<T, LspError>>,
    ) -> Result<T, LspError> {
        if method == ExecuteCommand::METHOD {
            call.await
        } else {
            self.bounded(call).await
        }
    }

    pub fn log_since(&self, seq: u64) -> Vec<LogEntry> {
        self.0.log.lock().since(seq)
    }

    /// Start incremental so the writer can adapt queued batches to the negotiated sync kind.
    pub fn doc_sync(&self) -> DocSync {
        DocSync::new(self.status().sync.unwrap_or(SyncKind::Incremental))
    }

    /// Waits for explicit startup. The supervisor owns the connect deadline.
    pub async fn started(&self, tok: &CancelToken) -> Result<(), LspError> {
        self.0.connected(tok).await.map(drop)
    }

    /// Unlike [`Self::started`], this wait counts against the request timeout.
    pub async fn ready(&self, tok: &CancelToken) -> Result<ServerStatus, LspError> {
        let (_, status) = self.bounded(self.0.connected(tok)).await?;
        Ok(status)
    }

    /// The request timeout does not apply to `workspace/executeCommand`.
    /// If `tok` is cancelled or the future is dropped while a sent request is still unanswered,
    /// the peer tries to send `$/cancelRequest`.
    pub async fn request<R: Request>(&self, p: R::Params, tok: &CancelToken) -> Result<R::Result, LspError> {
        let params = RawJson::encode(&p).map_err(|e| LspError::Encode(e.to_string()))?;
        self.request_encoded::<R>(params, tok).await
    }

    pub async fn request_encoded<R: Request>(
        &self,
        params: RawJson,
        tok: &CancelToken,
    ) -> Result<R::Result, LspError> {
        let call = self.send(R::METHOD, Some(params), tok);
        let (sent, response) = self.wait_for_reply(R::METHOD, call).await?;
        self.decode::<R>(sent, response, tok).await
    }

    /// Cancel if the server or generation that supplied the data has changed.
    pub async fn request_on<R: Request>(
        &self,
        connection: (u64, u64),
        params: R::Params,
        tok: &CancelToken,
    ) -> Result<R::Result, LspError> {
        let params = RawJson::encode(&params).map_err(|e| LspError::Encode(e.to_string()))?;
        self.request_encoded_on::<R>(connection, params, tok).await
    }

    pub async fn request_encoded_on<R: Request>(
        &self,
        connection: (u64, u64),
        params: RawJson,
        tok: &CancelToken,
    ) -> Result<R::Result, LspError> {
        let conn = self
            .0
            .connection()
            .filter(|conn| (self.id(), conn.generation) == connection)
            .ok_or(LspError::Cancelled)?;
        let call = self.send_on(&conn, R::METHOD, Some(params), tok);
        let (sent, response) = self.wait_for_reply(R::METHOD, call).await?;
        self.decode::<R>(sent, response, tok).await
    }

    /// Uses the caller's deadline so it can include discovery and preparation. The deadline ends
    /// on receipt of the reply, before decoding.
    pub async fn request_until<R: Request>(
        &self,
        params: R::Params,
        tok: &CancelToken,
        deadline: Instant,
    ) -> Result<R::Result, LspError> {
        let params = RawJson::encode(&params).map_err(|e| LspError::Encode(e.to_string()))?;
        let (sent, response) = tokio::time::timeout_at(deadline, self.send(R::METHOD, Some(params), tok))
            .await
            .map_err(|_| LspError::Timeout {
                server: Arc::clone(&self.0.spec.name),
            })??;
        self.decode::<R>(sent, response, tok).await
    }

    async fn send(
        &self,
        method: &str,
        params: Option<RawJson>,
        tok: &CancelToken,
    ) -> Result<(Instant, ned_rpc::peer::Response), LspError> {
        let (conn, _) = self.0.connected(tok).await?;
        self.send_on(&conn, method, params, tok).await
    }

    /// Recheck the generation under the state lock. A restart can race the caller.
    async fn send_on(
        &self,
        conn: &Connection,
        method: &str,
        params: Option<RawJson>,
        tok: &CancelToken,
    ) -> Result<(Instant, ned_rpc::peer::Response), LspError> {
        let (queued, wait) = oneshot::channel();
        let message = Message::Request {
            params,
            cancel: tok.clone(),
            queued,
        };
        let queued = {
            let state = self.0.state.lock();
            if state.generation != conn.generation {
                return Err(self.0.not_running(ErrorKind::Cancelled, "the connection ended"));
            }
            self.0.outgoing.push(Outbound {
                generation: conn.generation,
                method: method.to_owned().into(),
                message,
            })
        };
        if !queued.accepted {
            queued.retire();
            return Err(self.0.queue_error());
        }
        let failed = |err| LspError::from_peer(&self.0.spec.name, err);
        let (sent, pending) = tokio::select! {
            biased;
            () = tok.cancelled() => return Err(LspError::Cancelled),
            () = self.0.outgoing.overflowed() => return Err(self.0.queue_error()),
            reason = conn.peer.closed() => return Err(LspError::Closed { server: Arc::clone(&self.0.spec.name), reason }),
            result = wait => result.map_err(|_| self.0.not_running(ErrorKind::Cancelled, "the connection ended"))?.map_err(failed)?,
        };
        let response = pending.receive(tok).await.map_err(failed)?;
        Ok((sent, response))
    }

    async fn decode<R: Request>(
        &self,
        sent: Instant,
        response: ned_rpc::peer::Response,
        tok: &CancelToken,
    ) -> Result<R::Result, LspError> {
        let result = response.decode::<Shaped<R::Result>>(tok).await;
        self.0
            .answered(R::METHOD, sent, result)
            .await
            .map(|shaped| shaped.0)
    }

    pub async fn request_raw(
        &self,
        method: &str,
        params: Option<RawJson>,
        tok: &CancelToken,
    ) -> Result<RawJson, LspError> {
        self.wait_for_reply(method, async {
            let (sent, response) = self.send(method, params, tok).await?;
            let result = response.raw(tok).await;
            self.0.answered(method, sent, result).await
        })
        .await
    }

    /// Queue in order during startup. Drop notifications while the server is down.
    pub fn notify<N: Notification>(&self, p: N::Params) {
        let encode = Box::new(move || RawJson::encode(&p));
        self.0
            .notify(N::METHOD, Message::params(UNKNOWN_SIZE, None, encode));
    }

    /// LSP requires closing an already open document before sending another `didOpen`.
    /// Returns the server id and connection generation used for this open.
    pub fn did_open(&self, uri: Uri, language_id: &str, version: i32, text: Text) -> (u64, u64) {
        let opened = uri.clone();
        let original = text.clone();
        let language_id = language_id.to_owned();
        let open = DidOpen {
            uri: &uri,
            language_id: &language_id,
            version,
            text: &text,
        };
        let bytes = open.message_bytes();
        let summary = format!("{uri} version {version}, {} bytes", text.len());
        let encode = move || {
            RawJson::encode(&DidOpen {
                uri: &uri,
                language_id: &language_id,
                version,
                text: &text,
            })
        };
        let message = Message::params(bytes, Some(summary), Box::new(encode));
        let mut state = self.0.state.lock();
        let generation = state.generation;
        let closed = state
            .open
            .contains_key(&opened)
            .then(|| self.0.queue(&state, "textDocument/didClose", close(&opened)));
        let queued = self.0.queue(&state, "textDocument/didOpen", message);
        let previous = if queued.accepted {
            state.open.insert(opened, original)
        } else {
            Some(original)
        };
        drop(state);
        if let Some(previous) = previous {
            ned_base::defer_drop(previous);
        }
        if let Some(closed) = closed {
            closed.retire();
        }
        queued.retire();
        (self.id(), generation)
    }

    /// Drop changes until the document has been reopened on the current connection.
    /// Returns whether the batch was queued.
    pub fn did_change(&self, uri: &Uri, version: i32, batch: SyncBatch) -> bool {
        let mut state = self.0.state.lock();
        let sync = state.conn.as_ref().map(|conn| conn.sync);
        if sync == Some(SyncKind::None) {
            drop(state);
            ned_base::defer_drop(batch);
            return false;
        }
        let Some(previous) = state.open.get_mut(uri) else {
            drop(state);
            let note = format!("textDocument/didChange of {uri}, which is not open: dropped");
            self.0.log.lock().push(LogKind::Event, &note);
            ned_base::defer_drop(batch);
            return false;
        };
        let before = std::mem::replace(previous, batch.text().clone());
        let (changes, unused) = Message::changes(uri.clone(), version, before, batch, sync);
        let queued = self.0.queue(&state, "textDocument/didChange", changes);
        drop(state);
        if let Some(unused) = unused {
            ned_base::defer_drop(unused);
        }
        let accepted = queued.accepted;
        queued.retire();
        accepted
    }

    pub fn did_close(&self, uri: &Uri) {
        let mut state = self.0.state.lock();
        if let Some(previous) = state.open.remove(uri) {
            let queued = self.0.queue(&state, "textDocument/didClose", close(uri));
            drop(state);
            ned_base::defer_drop(previous);
            queued.retire();
        }
    }

    /// The saved snapshot is sent only when the server requests it, even for a save during startup.
    /// Returns whether this supplied the document text to a server that takes no changes.
    pub fn did_save(&self, uri: &Uri, text: Option<Text>) -> bool {
        let state = self.0.state.lock();
        if !state.open.contains_key(uri) {
            return false;
        }
        let conn = state.conn.as_deref();
        let wants_text = conn.map(Connection::wants_save_text);
        let replaces =
            text.is_some() && wants_text == Some(true) && conn.is_some_and(|c| c.sync == SyncKind::None);
        let save = Message::save(uri.clone(), text, wants_text);
        let queued = self.0.queue(&state, "textDocument/didSave", save);
        drop(state);
        let sent = queued.accepted && replaces;
        queued.retire();
        sent
    }

    /// The server and generation with an open document, including one queued during startup.
    pub fn open_connection(&self, uri: &Uri) -> Option<(u64, u64)> {
        let state = self.0.state.lock();
        state
            .open
            .contains_key(uri)
            .then_some((self.id(), state.generation))
    }

    pub fn is_open(&self, uri: &Uri) -> bool {
        self.open_connection(uri).is_some()
    }

    /// Request shutdown without waiting. Use [`Self::stopped`] to wait for the supervisor.
    pub fn shutdown(&self) {
        self.0.control.send_modify(|control| control.stop = true);
    }

    /// A stopped or failed server enters `Restarting` before this returns unless a previous
    /// kill still awaits confirmation.
    /// Returns the request number published with its replacement.
    pub fn restart(&self) -> u64 {
        let mut restart_request = 0;
        self.0.control.send_modify(|control| {
            control.stop = false;
            control.restart_request += 1;
            restart_request = control.restart_request;
        });
        self.supervise();
        restart_request
    }

    pub async fn stopped(&self) -> ServerStatus {
        let mut status = self.subscribe();
        // The sender lives as long as the server, so the wait ends only when the server is down.
        status
            .wait_for(|status| status.phase.is_down())
            .await
            .map_or_else(|_| self.status(), |matched| matched.clone())
    }
}

impl fmt::Debug for ServerHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerHandle")
            .field("id", &self.0.id)
            .field("name", &self.0.spec.name)
            .field("root", &self.0.root)
            .field("phase", &self.0.status.borrow().phase)
            .finish()
    }
}

fn close(uri: &Uri) -> Message {
    let params = DidCloseTextDocumentParams {
        text_document: TextDocumentIdentifier { uri: uri.to_lsp() },
    };
    Message::params(0, None, Box::new(move || RawJson::encode(&params)))
}

impl Server {
    pub(crate) fn folder_name(&self) -> String {
        self.root.file_name().map_or_else(
            || self.root.display().to_string(),
            |name| name.to_string_lossy().into_owned(),
        )
    }

    pub(crate) fn connection(&self) -> Option<Arc<Connection>> {
        self.state.lock().conn.clone()
    }

    pub(crate) fn wants_restart(&self, reconnect_after: Duration) -> bool {
        self.wants_restart_at(reconnect_after, Instant::now())
    }

    fn wants_restart_at(&self, reconnect_after: Duration, now: Instant) -> bool {
        if self.control.borrow().stop {
            return true;
        }
        let failed = self.status.borrow().phase == ServerPhase::Failed;
        failed
            && self
                .state
                .lock()
                .down_at
                .is_some_and(|at| now.saturating_duration_since(at) >= reconnect_after)
    }

    async fn connected(&self, tok: &CancelToken) -> Result<(Arc<Connection>, ServerStatus), LspError> {
        let mut status = self.status.subscribe();
        loop {
            {
                // Hold the connection through the matching status read. The supervisor publishes
                // Running after installing it, and removes it before announcing a disconnect.
                let state = self.state.lock();
                let seen = status.borrow_and_update();
                if let Some(error) = self.down_error(&seen) {
                    return Err(error);
                }
                if let Some(conn) = &state.conn
                    && seen.phase == ServerPhase::Running
                    && seen.generation == conn.generation
                {
                    return Ok((Arc::clone(conn), seen.clone()));
                }
            }
            tokio::select! {
                biased;
                () = tok.cancelled() => return Err(LspError::Cancelled),
                changed = status.changed() => if changed.is_err() {
                    return Err(self.not_running(ErrorKind::Cancelled, "the server was dropped"));
                },
            }
        }
    }

    async fn answered<T>(
        &self,
        method: &str,
        sent: Instant,
        result: Result<T, PeerError>,
    ) -> Result<T, LspError> {
        let result = match result {
            // A server's error data may be an arbitrary JSON tree. Even destroying
            // it can take a long poll, so reduce it to the public error on the pool.
            Err(error @ PeerError::Remote(_)) => {
                let name = Arc::clone(&self.spec.name);
                Err(self
                    .cx
                    .cpu
                    .run(ned_base::Prio::Interactive, CancelToken::detached(), move |_| {
                        LspError::from_peer(&name, error)
                    })
                    .await
                    .unwrap_or(LspError::Cancelled))
            }
            other => other.map_err(|error| LspError::from_peer(&self.spec.name, error)),
        };
        let took = sent.elapsed().as_secs_f64() * 1e3;
        let outcome = match &result {
            Ok(_) => format!("{method} answered in {took:.1} ms"),
            Err(error) => format!("{method} failed after {took:.1} ms: {error}"),
        };
        self.log.lock().push(LogKind::Received, &outcome);
        result
    }

    fn notify(&self, method: &'static str, message: Message) {
        let queued = self.queue(&self.state.lock(), method, message);
        queued.retire();
    }

    fn queue(&self, state: &State, method: &'static str, message: Message) -> Push {
        let item = Outbound {
            generation: state.generation,
            method: method.into(),
            message,
        };
        if self.status.borrow().phase.is_down() {
            return Push::rejected(item);
        }
        self.outgoing.push(item)
    }

    fn queue_error(&self) -> LspError {
        self.not_running(
            ErrorKind::Busy,
            "notification queue full, the server is not keeping up with edits",
        )
    }

    pub(crate) fn is_current(&self, generation: u64) -> bool {
        self.state.lock().generation == generation
    }

    fn down_error(&self, status: &ServerStatus) -> Option<LspError> {
        if !status.phase.is_down() {
            return None;
        }
        Some(status.error.clone().unwrap_or_else(|| {
            let reason = if status.phase == ServerPhase::Stopped {
                "it was shut down"
            } else {
                "it failed"
            };
            self.not_running(ErrorKind::Cancelled, reason)
        }))
    }

    pub(crate) fn not_running(&self, kind: ErrorKind, reason: impl Into<Arc<str>>) -> LspError {
        LspError::NotRunning {
            server: Arc::clone(&self.spec.name),
            kind,
            reason: reason.into(),
        }
    }

    pub(crate) fn log_message(&self, kind: LogKind, head: &str, json: Option<&RawJson>) {
        let json = json.map_or(&[][..], RawJson::as_bytes);
        self.log.lock().push_json(kind, head, json);
    }

    pub(crate) fn log_event(&self, what: &str) {
        tracing::info!(target: "ned_lsp", server = %self.spec.name, "{what}");
        self.log.lock().push(LogKind::Event, what);
    }

    /// Publishes to watchers without notifying the delegate.
    pub(crate) fn publish(&self, change: impl FnOnce(&mut ServerStatus)) -> ServerStatus {
        self.status.send_modify(change);
        self.status.borrow().clone()
    }

    pub(crate) fn update_status(self: &Arc<Self>, change: impl FnOnce(&mut ServerStatus)) {
        let status = self.publish(change);
        self.tell(ServerEvent::Status(status));
    }

    /// Contain delegate panics so they cannot take down the supervisor or connection reader.
    pub(crate) fn tell(self: &Arc<Self>, event: ServerEvent) {
        let server = ServerHandle(Arc::clone(self));
        let told = catch_unwind(AssertUnwindSafe(|| self.cx.delegate.event(&server, event)));
        if told.is_err() {
            self.log_event("the client's delegate panicked on an event");
        }
    }
}
