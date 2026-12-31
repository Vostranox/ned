// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Claude Code discovers the loopback WebSocket through the lockfile or `CLAUDE_CODE_SSE_PORT`.
//! Diagnostics and selection sharing must skip private files under every alias.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use futures_util::future::{self, BoxFuture, Either};
use ned_api::methods::buffer::hidden;
use ned_api::methods::reach;
use ned_api::server::identity::{Identified, Registration, Roles};
use ned_base::{CallerId, CancelToken, Clock, CpuPool, Prio, SessionId, TermId};
use ned_core::api_registry::ApiViews;
use ned_core::edit::open_tx::Origin;
use ned_core::event::EventKind;
use ned_core::files::attribution::{self, Claimant};
use ned_core::proposal::{Proposal, ProposalChange, ProposalOutcome, ProposalTarget};
use ned_core::registry::{OwnerClass, RegisterError, Registrar};
use ned_core::runtime::CoreSender;
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_platform::file_uri;
use ned_platform::proc::ProcessInspector;
use ned_proc::{EnvPolicy, Reach};
use ned_rpc::{
    Dialect, Incoming, Limits, Notification, Offload, Peer, PeerConfig, RawJson, Reply, Request, RpcError,
};
use ned_text::Text;
use parking_lot::{Mutex, MutexGuard, RwLock};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Deserialize;
use serde_json::json;
use subtle::ConstantTimeEq as _;
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Handle;
use tokio::sync::{Notify, watch};
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request as HttpRequest, Response};
use tokio_tungstenite::tungstenite::http::{HeaderMap, HeaderValue, StatusCode};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use super::lockfile;
use super::mcp::{self, DiagnosticsScope, OpenDiff, ToolCall};
use crate::hub;
use crate::review::proposal::{OPEN_DIFF, ide_review, withdraw};

pub const PORT_VAR: &str = "CLAUDE_CODE_SSE_PORT";

pub const TOKEN_HEADER: &str = "x-claude-code-ide-authorization";

pub const SUBPROTOCOL: &str = "mcp";

pub const SELECTION_DEBOUNCE: Duration = Duration::from_millis(50);

const SELECTION_TEXT_CAP: usize = 16 * 1024;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// On EMFILE the connection stays pending, so retrying immediately would spin.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdeOptions {
    pub lock_dir: Option<PathBuf>,
    pub export: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Starting,
    Listening(u16),
    Down(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    Token,
    /// Browsers send `Origin`. Claude doesn't.
    Origin,
    /// The `Host` is not the server's loopback address (DNS rebinding).
    Host,
}

struct Conn {
    peer: Peer,
    /// Outstanding requests hold the same registration until the last one ends.
    caller: Arc<Registration>,
    clearing: bool,
    session: Option<SessionId>,
    pid: Option<u32>,
    terminal: Option<TermId>,
    project: Option<PathBuf>,
    last_selection: Option<Arc<str>>,
    /// Claude closes the diff tab after a terminal decision and all diff tabs before each prompt.
    diffs: FxHashMap<String, CancelToken>,
}

impl Conn {
    fn new(peer: Peer, caller: Arc<Registration>) -> Self {
        Self {
            peer,
            caller,
            clearing: false,
            session: None,
            pid: None,
            terminal: None,
            project: None,
            last_selection: None,
            diffs: FxHashMap::default(),
        }
    }
}

struct Shared {
    token: String,
    options: IdeOptions,
    rt: Handle,
    core: CoreSender,
    cpu: CpuPool,
    offload: Offload,
    clock: Arc<dyn Clock>,
    epoch: Instant,
    views: ApiViews,
    inspector: Arc<dyn ProcessInspector>,
    roles: Roles,
    env: Arc<EnvPolicy>,
    status: watch::Sender<Status>,
    roots: watch::Sender<Vec<PathBuf>>,
    roots_seen: AtomicU64,
    /// The writer owns the path until shutdown takes it under the same lock.
    lockfile: Mutex<Option<PathBuf>>,
    conns: Mutex<FxHashMap<u64, Conn>>,
    /// Only connections with a project need selection updates.
    listeners: AtomicUsize,
    next_conn: AtomicU64,
    unshared: RwLock<FxHashSet<PathBuf>>,
    selection: Notify,
    /// When the selection last moved, in nanoseconds since `epoch`.
    moved: AtomicU64,
    /// While armed, moves only record their time.
    armed: AtomicBool,
    stop: CancelToken,
}

impl Shared {
    fn placed(&self, ed: &Editor) -> MutexGuard<'_, FxHashMap<u64, Conn>> {
        let mut conns = self.conns.lock();
        let mut found = false;
        for conn in conns.values_mut().filter(|c| c.session.is_none()) {
            found |= place_lazily(ed, &self.roles, conn);
        }
        if found {
            self.recount(&conns);
        }
        conns
    }

    fn recount(&self, conns: &FxHashMap<u64, Conn>) {
        let n = conns.values().filter(|c| c.project.is_some()).count();
        self.listeners.store(n, Ordering::Relaxed);
    }

    fn since_epoch(&self) -> u64 {
        let elapsed = self.clock.now().saturating_duration_since(self.epoch);
        u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
    }
}

#[derive(Clone)]
pub struct IdeServer(Arc<Shared>);

impl std::fmt::Debug for IdeServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IdeServer")
            .field("status", &*self.0.status.borrow())
            .finish_non_exhaustive()
    }
}

impl IdeServer {
    pub fn status(&self) -> Status {
        self.0.status.borrow().clone()
    }

    pub fn token(&self) -> &str {
        &self.0.token
    }

    pub async fn ready(&self) -> Result<u16, String> {
        let mut status = self.0.status.subscribe();
        loop {
            match status.borrow_and_update().clone() {
                Status::Listening(port) => return Ok(port),
                Status::Down(why) => return Err(why),
                Status::Starting => {}
            }
            status
                .changed()
                .await
                .map_err(|_| "the server is gone".to_owned())?;
        }
    }

    /// The path can be known before the file is written.
    pub fn lockfile(&self) -> Option<PathBuf> {
        let Status::Listening(port) = self.status() else {
            return None;
        };
        let dir = self.0.options.lock_dir.as_deref()?;
        Some(lockfile::path(dir, port))
    }

    pub fn connections(&self) -> usize {
        self.0.conns.lock().len()
    }

    /// Await the returned future to let the pool remove the lockfile.
    /// Dropping it before the pool starts can leave the lockfile behind.
    pub fn stop(&self) -> impl Future<Output = ()> + Send + use<> {
        {
            // Serialize publication and peer admission with the final status and environment.
            let conns = self.0.conns.lock();
            self.0.stop.cancel();
            if self.0.options.export {
                self.0.env.export(PORT_VAR, None, Reach::TERMINALS);
            }
            for conn in conns.values() {
                conn.peer.close();
            }
            self.0.status.send_replace(Status::Down("stopped".to_owned()));
        }
        let shared = Arc::clone(&self.0);
        let removed = self.0.cpu.run(Prio::Io, CancelToken::never(), move |_| {
            if let Some(lock) = shared.lockfile.lock().take()
                && let Err(err) = lockfile::remove(&lock)
            {
                tracing::warn!(target: "ned_agents", %err, "the IDE lockfile stays");
            }
        });
        async move {
            let _ = removed.await;
        }
    }
}

pub fn server(ed: &Editor) -> Option<IdeServer> {
    ed.ext.get::<IdeServer>().cloned()
}

/// Returns the existing server even if it stopped.
pub fn start(cx: &mut Cx<'_>, options: IdeOptions) -> Result<IdeServer, CmdError> {
    if let Some(running) = server(cx.editor()) {
        return Ok(running);
    }
    let shared = configure(cx, options)?;
    let ed = cx.editor();
    let server = IdeServer(Arc::clone(&shared));
    ed.ext.insert(server.clone());
    // Waiting for `view.selection_changed` after publication would cost a second turn
    // and snapshot per key.
    let unit = ed.units.open("claude ide server");
    let mut reg = Registrar::new(ed, unit, OwnerClass::Base);
    for kind in [EventKind::CommandPost, EventKind::FocusChanged] {
        super::on(&mut reg, kind, |cx| nudge(cx.editor()));
    }
    shared.rt.spawn(serve(Arc::clone(&shared)));
    Ok(server)
}

fn configure(cx: &mut Cx<'_>, options: IdeOptions) -> Result<Arc<Shared>, CmdError> {
    let token = lockfile::token().map_err(|e| CmdError::user(format!("No token for the IDE server: {e}")))?;
    let sv = cx.services().clone();
    let ed = cx.editor();
    let views = ed
        .ext
        .get::<ApiViews>()
        .cloned()
        .ok_or_else(|| CmdError::user("This editor publishes no API view"))?;
    let (roots, generation) = (project_roots(ed), ed.projects.roots_generation());
    Ok(Arc::new(Shared {
        token,
        options,
        rt: sv.rt.clone(),
        core: sv.core.clone(),
        cpu: sv.cpu.clone(),
        offload: Offload::on(sv.cpu.clone()),
        epoch: sv.clock.now(),
        clock: Arc::clone(&sv.clock),
        views,
        inspector: Arc::clone(&sv.inspector),
        roles: ed.ext.get_or_default::<Roles>().clone(),
        env: Arc::clone(&sv.env),
        status: watch::Sender::new(Status::Starting),
        roots: watch::Sender::new(roots),
        roots_seen: AtomicU64::new(generation),
        lockfile: Mutex::new(None),
        conns: Mutex::default(),
        listeners: AtomicUsize::new(0),
        next_conn: AtomicU64::new(1),
        unshared: RwLock::default(),
        selection: Notify::new(),
        moved: AtomicU64::new(0),
        armed: AtomicBool::new(false),
        stop: CancelToken::detached(),
    }))
}

fn project_roots(ed: &Editor) -> Vec<PathBuf> {
    ed.projects.roots().map(Path::to_path_buf).collect()
}

async fn serve(shared: Arc<Shared>) {
    let listener = match TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await {
        Ok(listener) => listener,
        Err(err) => return down(&shared, &format!("cannot listen: {err}")),
    };
    let port = match listener.local_addr() {
        Ok(addr) => addr.port(),
        Err(err) => return down(&shared, &format!("no port: {err}")),
    };
    {
        let _connections = shared.conns.lock();
        if shared.stop.is_cancelled() {
            return;
        }
        if shared.options.export {
            shared
                .env
                .export(PORT_VAR, Some(port.to_string().into()), Reach::TERMINALS);
        }
        if let Some(dir) = shared.options.lock_dir.clone() {
            shared.rt.spawn(keep_lockfile(Arc::clone(&shared), dir, port));
        }
        shared.rt.spawn(share_selections(Arc::clone(&shared)));
        shared.status.send_replace(Status::Listening(port));
    }
    let mut failing = false;
    loop {
        let accepted =
            match future::select(Box::pin(shared.stop.cancelled()), Box::pin(listener.accept())).await {
                Either::Left(_) => return,
                Either::Right((accepted, _)) => accepted,
            };
        match accepted {
            Ok((stream, _)) => {
                failing = false;
                shared.rt.spawn(connection(Arc::clone(&shared), stream, port));
            }
            Err(err) => {
                if !failing {
                    tracing::warn!(target: "ned_agents", %err, "the IDE server cannot accept connections");
                    failing = true;
                }
                let rest = Box::pin(tokio::time::sleep(ACCEPT_BACKOFF));
                if let Either::Left(_) = future::select(Box::pin(shared.stop.cancelled()), rest).await {
                    return;
                }
            }
        }
    }
}

fn down(shared: &Shared, why: &str) {
    tracing::warn!(target: "ned_agents", "the Claude IDE server is down: {why}");
    let _connections = shared.conns.lock();
    if !shared.stop.is_cancelled() {
        shared.status.send_replace(Status::Down(why.to_owned()));
    }
}

async fn keep_lockfile(shared: Arc<Shared>, dir: PathBuf, port: u16) {
    let mut roots = shared.roots.subscribe();
    loop {
        let content = lockfile::LockContent::new(&roots.borrow_and_update(), &shared.token);
        let (dir, writer) = (dir.clone(), Arc::clone(&shared));
        let written = shared
            .cpu
            .run(Prio::Io, shared.stop.clone(), move |_| {
                let mut path = writer.lockfile.lock();
                if writer.stop.is_cancelled() {
                    return Ok(());
                }
                lockfile::write(&dir, port, &content).map(|written| *path = Some(written))
            })
            .await;
        match written {
            Ok(Ok(())) => {}
            Ok(Err(err)) => tracing::warn!(target: "ned_agents", %err, "no IDE lockfile"),
            Err(_) => return,
        }
        let changed = future::select(Box::pin(shared.stop.cancelled()), Box::pin(roots.changed())).await;
        if matches!(changed, Either::Left(_) | Either::Right((Err(_), _))) {
            return;
        }
    }
}

/// Returns whether the client requested the `mcp` subprotocol.
pub fn check_upgrade(headers: &HeaderMap, token: &str, port: u16) -> Result<bool, Refusal> {
    let presented = headers.get(TOKEN_HEADER).map(HeaderValue::as_bytes);
    if !presented.is_some_and(|p| bool::from(p.ct_eq(token.as_bytes()))) {
        return Err(Refusal::Token);
    }
    if headers.contains_key("origin") {
        return Err(Refusal::Origin);
    }
    let host = headers.get("host").and_then(|v| v.to_str().ok());
    let loopback = host.is_some_and(|h| h == format!("127.0.0.1:{port}") || h == format!("localhost:{port}"));
    if !loopback {
        return Err(Refusal::Host);
    }
    let mcp = headers
        .get_all("sec-websocket-protocol")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| v.split(',').any(|p| p.trim() == SUBPROTOCOL));
    Ok(mcp)
}

#[expect(
    clippy::result_large_err,
    reason = "tungstenite's handshake callback returns its error response by value"
)]
async fn connection(shared: Arc<Shared>, stream: TcpStream, port: u16) {
    let token = shared.token.clone();
    let check = move |req: &HttpRequest, mut resp: Response| -> Result<Response, ErrorResponse> {
        match check_upgrade(req.headers(), &token, port) {
            Ok(mcp) => {
                if mcp {
                    resp.headers_mut()
                        .insert("sec-websocket-protocol", HeaderValue::from_static(SUBPROTOCOL));
                }
                Ok(resp)
            }
            Err(refusal) => {
                tracing::warn!(target: "ned_agents", ?refusal, "an IDE connection was refused");
                let mut refused = ErrorResponse::new(Some("forbidden".to_owned()));
                *refused.status_mut() = StatusCode::FORBIDDEN;
                Err(refused)
            }
        }
    };
    let limits = Limits::API;
    let config = WebSocketConfig::default()
        .max_message_size(Some(limits.max_message))
        .max_frame_size(Some(limits.max_message));
    let upgrade = tokio_tungstenite::accept_hdr_async_with_config(stream, check, Some(config));
    let upgrade = tokio::time::timeout(HANDSHAKE_TIMEOUT, upgrade);
    let Either::Right((result, _)) =
        future::select(Box::pin(shared.stop.cancelled()), Box::pin(upgrade)).await
    else {
        return;
    };
    let socket = match result {
        Ok(Ok(socket)) => socket,
        Ok(Err(err)) => {
            tracing::debug!(target: "ned_agents", %err, "an IDE upgrade failed");
            return;
        }
        Err(_) => {
            tracing::debug!(target: "ned_agents", "an IDE upgrade timed out");
            return;
        }
    };
    let (reader, writer) = ned_rpc::framing::ws_text::split(socket, &limits);
    let id = shared.next_conn.fetch_add(1, Ordering::Relaxed);
    let registration = Arc::new(shared.roles.register_caller(None, None));
    let caller = registration.id();
    let handler = Handler {
        shared: Arc::clone(&shared),
        conn: id,
    };
    let config = PeerConfig::new(format!("claude-ide:{id}"), Dialect::MCP, limits)
        .with_offload(shared.offload.clone());
    let peer = {
        let mut conns = shared.conns.lock();
        if shared.stop.is_cancelled() {
            return;
        }
        let peer = Peer::start(&shared.rt, config, reader, writer, handler);
        conns.insert(id, Conn::new(peer.clone(), Arc::clone(&registration)));
        peer
    };
    let reason = peer.closed().await;
    tracing::debug!(target: "ned_agents", ?reason, "an IDE connection closed");
    {
        let mut conns = shared.conns.lock();
        if let Some(entry) = conns.remove(&id) {
            for tab in entry.diffs.values() {
                tab.cancel();
            }
        }
        shared.recount(&conns);
    }
    // After disconnect no caller remains to receive the review decision.
    let _ = shared
        .core
        .call("claude ide closed", move |cx| withdraw(cx.editor(), caller, None))
        .await;
}

#[derive(Deserialize)]
struct Connected {
    pid: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InitializeParams {
    #[serde(default)]
    protocol_version: Option<String>,
}

struct Handler {
    shared: Arc<Shared>,
    conn: u64,
}

impl Incoming for Handler {
    fn request(&self, _peer: &Peer, request: Request, cancel: CancelToken) -> BoxFuture<'static, Reply> {
        let shared = Arc::clone(&self.shared);
        let conn = self.conn;
        Box::pin(async move {
            if request.method == "tools/call" {
                // `openDiff` can send a whole file, so offload large requests.
                let params = request.params;
                let len = params.as_ref().map_or(0, RawJson::len);
                let call = shared
                    .offload
                    .run(len, &cancel, move || mcp::parse_call(params.as_ref()))
                    .await
                    .map_err(|_| RpcError::cancelled())??;
                return call_tool(&shared, conn, call, cancel).await;
            }
            let answer = match request.method.as_str() {
                "initialize" => {
                    let asked: Option<InitializeParams> =
                        request.params.as_ref().and_then(|p| p.decode().ok());
                    let version = asked.and_then(|p| p.protocol_version);
                    mcp::initialize_result(version.as_deref(), env!("CARGO_PKG_VERSION"))
                }
                "ping" => json!({}),
                "tools/list" => mcp::tools(),
                "resources/list" => json!({ "resources": [] }),
                "prompts/list" => json!({ "prompts": [] }),
                other => return Err(RpcError::method_not_found(other)),
            };
            RawJson::encode(&answer).map_err(RpcError::internal)
        })
    }

    fn notification(&self, _peer: &Peer, notification: Notification) -> BoxFuture<'static, ()> {
        if notification.method == "ide_connected"
            && let Ok(connected) = notification.params::<Connected>()
        {
            let shared = Arc::clone(&self.shared);
            let conn = self.conn;
            // Reading the process table must not block the connection reader.
            self.shared.rt.spawn(identify(shared, conn, connected.pid));
        }
        Box::pin(future::ready(()))
    }
}

async fn call_tool(shared: &Arc<Shared>, conn: u64, call: ToolCall, cancel: CancelToken) -> Reply {
    let answer = match call {
        ToolCall::OpenDiff(diff) => return open_diff(shared, conn, diff, cancel).await,
        ToolCall::CloseTab { tab_name } => {
            if let Some(tab) = shared
                .conns
                .lock()
                .get_mut(&conn)
                .and_then(|c| c.diffs.remove(&tab_name))
            {
                tab.cancel();
            }
            mcp::text_result([mcp::TAB_CLOSED])
        }
        ToolCall::CloseAllDiffTabs => {
            let tabs: Vec<CancelToken> = shared
                .conns
                .lock()
                .get_mut(&conn)
                .map(|c| c.diffs.drain().map(|(_, tab)| tab).collect())
                .unwrap_or_default();
            for tab in &tabs {
                tab.cancel();
            }
            mcp::closed_all_answer(tabs.len())
        }
        ToolCall::GetDiagnostics { uri } => {
            let only = match uri.as_deref() {
                Some(uri) => {
                    Some(file_uri::to_path(uri).ok_or_else(|| RpcError::invalid_params("not a file URI"))?)
                }
                None => None,
            };
            let project = shared.conns.lock().get(&conn).and_then(|c| c.project.clone());
            let scope = match (&only, &project) {
                (Some(file), _) => DiagnosticsScope::File(file),
                (None, Some(project)) => DiagnosticsScope::Project(project),
                // Without a project there is no default scope for diagnostics.
                (None, None) => DiagnosticsScope::Nothing,
            };
            let view = shared.views.latest();
            let found = view.diagnostics.buffers.iter().map(|(b, d)| (*b, &d[..]));
            mcp::diagnostics_answer(&view.buffers, found, scope, |snap| hidden(snap).is_some())
        }
    };
    RawJson::encode(&answer).map_err(RpcError::internal)
}

async fn open_diff(shared: &Arc<Shared>, conn: u64, diff: OpenDiff, cancel: CancelToken) -> Reply {
    let path = PathBuf::from(&diff.new_file_path);
    if !path.is_absolute() {
        return Err(RpcError::invalid_params("new_file_path must be absolute"));
    }
    let tab = cancel.child();
    let caller = {
        let mut conns = shared.conns.lock();
        let entry = conns
            .get_mut(&conn)
            .ok_or_else(|| RpcError::internal("the connection is gone"))?;
        if let Some(older) = entry.diffs.insert(diff.tab_name.clone(), tab.clone()) {
            older.cancel();
        }
        Arc::clone(&entry.caller)
    };
    let decided = decide(shared, conn, caller.id(), &path, &diff, &tab).await;
    if let Some(entry) = shared.conns.lock().get_mut(&conn)
        && entry.diffs.get(&diff.tab_name).is_some_and(|t| t.same(&tab))
    {
        entry.diffs.remove(&diff.tab_name);
    }
    let outcome = decided?;
    // FILE_SAVED sends the whole file back, including the user's edits.
    let len = diff.new_file_contents.len();
    let answer = move || mcp::open_diff_answer(&outcome, &diff.new_file_contents, &diff.tab_name);
    shared
        .offload
        .run(len, &CancelToken::detached(), answer)
        .await
        .map_err(|_| RpcError::cancelled())?
        .map_err(RpcError::internal)
}

/// Reading a file on another machine would connect before the user saw the proposal.
async fn decide(
    shared: &Arc<Shared>,
    conn: u64,
    caller: CallerId,
    path: &Path,
    diff: &OpenDiff,
    tab: &CancelToken,
) -> Result<ProposalOutcome, RpcError> {
    let contents = diff.new_file_contents.clone();
    let Ok(text) = shared
        .offload
        .run(contents.len(), tab, move || Text::from(contents.as_str()))
        .await
    else {
        return Ok(ProposalOutcome::Rejected);
    };
    let (session, project) = place_of(shared, conn).await;
    let host = reach::machine(path);
    if host.is_some() && host != project.as_deref().and_then(reach::machine) {
        return Err(RpcError::invalid_params(
            "new_file_path must be a file of this machine",
        ));
    }
    let origin = session.map_or(Origin::Api(caller), Origin::Agent);
    let target = path.to_path_buf();
    let request = tab.clone();
    let review = shared.core.spawn_call(origin, move |core| {
        Box::pin(async move { review(&core, caller, (session, project), target, text, request).await })
    });
    match future::select(Box::pin(tab.cancelled()), Box::pin(review)).await {
        Either::Right((Ok(Ok(outcome)), _)) => Ok(outcome),
        // A failed review leaves the decision to Claude's dialog.
        Either::Right((Ok(Err(err)), _)) => Err(ned_api::methods::failure(&err)),
        Either::Right((Err(_), _)) => Err(RpcError::internal("the editor is gone")),
        Either::Left(_) => {
            // Claude's dialog was answered first. Killing the review buffer rejects the proposal.
            let request = tab.clone();
            let withdrawn = shared
                .core
                .call("claude close_tab", move |cx| {
                    withdraw(cx.editor(), caller, Some(&request))
                })
                .await;
            tracing::debug!(target: "ned_agents", ?withdrawn, "a diff's tab closed");
            Ok(ProposalOutcome::Rejected)
        }
    }
}

type Place = (Option<SessionId>, Option<PathBuf>);

async fn place_of(shared: &Arc<Shared>, conn: u64) -> Place {
    let place = |entry: &Conn| -> Place { (entry.session, entry.project.clone()) };
    let (known, pid) = {
        let conns = shared.conns.lock();
        let Some(entry) = conns.get(&conn) else {
            return (None, None);
        };
        (place(entry), entry.pid)
    };
    if known.0.is_some() || pid.is_none() {
        return known;
    }
    let placer = Arc::clone(shared);
    shared
        .core
        .call("claude ide session", move |cx| {
            placer.placed(cx.editor()).get(&conn).map(place)
        })
        .await
        .ok()
        .flatten()
        .unwrap_or(known)
}

/// Claim the file before replying. Claude writes it as soon as it hears.
async fn review(
    core: &AsyncCx,
    caller: CallerId,
    (session, project): Place,
    path: PathBuf,
    proposed: Text,
    tab: CancelToken,
) -> Result<ProposalOutcome, CmdError> {
    let withheld = reach::withheld(core, project, &path).await;
    let outcome = ide_review(
        core,
        Proposal {
            caller,
            target: ProposalTarget::Path(path.clone()),
            change: ProposalChange::Text(proposed),
            reason: Arc::from(OPEN_DIFF),
            writes: false,
            withheld,
        },
        session,
        tab,
    )
    .await?
    .outcome;
    if outcome != ProposalOutcome::Rejected {
        let by = session.map_or(Claimant::Api(caller), Claimant::Agent);
        core.update(|cx| attribution::claim(cx.editor(), &path, by, SystemTime::now()))?;
    }
    Ok(outcome)
}

async fn identify(shared: Arc<Shared>, conn: u64, pid: u32) {
    let (roles, inspector) = (shared.roles.clone(), Arc::clone(&shared.inspector));
    let found = tokio::task::spawn_blocking(move || {
        let identified = roles.identify(Some(pid), std::process::id(), |p| inspector.parent(p));
        (identified, inspector.cwd(pid))
    })
    .await;
    let Ok((identified, cwd)) = found else {
        return;
    };
    let terminal = identified.terminal;
    let placed = shared
        .core
        .call("claude ide_connected", move |cx| {
            place(cx.editor(), &identified, cwd.as_deref())
        })
        .await;
    if let Ok((session, project)) = placed {
        let mut conns = shared.conns.lock();
        if let Some(entry) = conns.get_mut(&conn) {
            entry.pid = Some(pid);
            entry.terminal = terminal;
            entry.session = session;
            entry.project = project;
            entry.last_selection = None;
        }
        shared.recount(&conns);
    }
    shared.selection.notify_one();
}

fn place(ed: &Editor, identified: &Identified, cwd: Option<&Path>) -> (Option<SessionId>, Option<PathBuf>) {
    let session = identified
        .session
        .or_else(|| super::session_of_terminal(ed, identified.terminal?));
    let project = session
        .and_then(|s| hub::session(ed, s))
        .and_then(|s| s.project)
        .or_else(|| cwd.and_then(|dir| hub::project_of(ed, dir)));
    (session, project)
}

/// Claude can connect before detection registers its process.
/// Use the saved terminal to avoid walking the process tree on the core.
fn place_lazily(ed: &Editor, roles: &Roles, conn: &mut Conn) -> bool {
    let Some(pid) = conn.pid else {
        return false;
    };
    let found = roles
        .identify(Some(pid), std::process::id(), |_| None)
        .session
        .or_else(|| super::session_of_terminal(ed, conn.terminal?));
    let Some(session) = found else {
        return false;
    };
    conn.session = Some(session);
    if let Some(project) = hub::session(ed, session).and_then(|s| s.project) {
        conn.project = Some(project);
        conn.last_selection = None;
    }
    true
}

async fn share_selections(shared: Arc<Shared>) {
    loop {
        if let Either::Left(_) = future::select(
            Box::pin(shared.stop.cancelled()),
            Box::pin(shared.selection.notified()),
        )
        .await
        {
            return;
        }
        if !rest(&shared).await {
            return;
        }
        send_selection(&shared);
    }
}

async fn rest(shared: &Shared) -> bool {
    loop {
        let seen = shared.moved.load(Ordering::SeqCst);
        let due = shared.epoch + Duration::from_nanos(seen) + SELECTION_DEBOUNCE;
        let waited = future::select(Box::pin(shared.stop.cancelled()), shared.clock.sleep_until(due)).await;
        if let Either::Left(_) = waited {
            return false;
        }
        if shared.moved.load(Ordering::SeqCst) != seen {
            continue;
        }
        shared.armed.store(false, Ordering::SeqCst);
        // A move between the look above and the store found the task armed and did not wake it.
        if shared.moved.load(Ordering::SeqCst) == seen {
            return true;
        }
        shared.armed.store(true, Ordering::SeqCst);
    }
}

fn send_selection(shared: &Shared) {
    if shared.listeners.load(Ordering::Relaxed) == 0 {
        return;
    }
    let view = shared.views.latest();
    let selections = &view.selections;
    let Some((_, buffer, sels)) = selections
        .focused
        .and_then(|focused| selections.views.iter().find(|(v, ..)| *v == focused))
    else {
        return;
    };
    // Switching to the agent's terminal should keep the last file's selection.
    let Some(snap) = view.buffers.get(*buffer) else {
        return;
    };
    let Some(path) = snap.path.as_deref() else {
        return;
    };
    if hidden(snap).is_some() {
        return;
    }
    let Some(sel) = sels.sels.get(sels.primary) else {
        return;
    };
    let mark = sel.mark.filter(|_| sels.region.is_active()).unwrap_or(sel.head);
    let (from, to) = (mark.min(sel.head), mark.max(sel.head));
    let Some(params) = mcp::selection_params(path, &snap.text, from, to, SELECTION_TEXT_CAP) else {
        return;
    };
    // A project Claude reached through a symbolic link is named by the file's canonical path.
    let canonical = snap.canonical.as_deref();
    let in_project =
        |project: &Path| path.starts_with(project) || canonical.is_some_and(|c| c.starts_with(project));
    let key: Arc<str> = Arc::from(params.to_string());
    let unshared = shared.unshared.read();
    for conn in shared.conns.lock().values_mut() {
        let Some(project) = conn.project.as_deref() else {
            continue;
        };
        if conn.clearing
            || !in_project(project)
            || unshared.contains(project)
            || conn.last_selection.as_ref() == Some(&key)
        {
            continue;
        }
        if conn.peer.try_notify(mcp::SELECTION_CHANGED, &params).is_ok() {
            conn.last_selection = Some(Arc::clone(&key));
        }
    }
}

pub(crate) fn nudge(ed: &Editor) {
    let Some(server) = server(ed) else {
        return;
    };
    let shared = &server.0;
    follow_roots(ed, shared);
    if shared.listeners.load(Ordering::Relaxed) == 0 {
        return;
    }
    shared.moved.store(shared.since_epoch(), Ordering::SeqCst);
    if !shared.armed.swap(true, Ordering::SeqCst) {
        shared.selection.notify_one();
    }
}

fn follow_roots(ed: &Editor, shared: &Shared) {
    let generation = ed.projects.roots_generation();
    if shared.roots_seen.swap(generation, Ordering::Relaxed) == generation {
        return;
    }
    shared.roots.send_if_modified(|current| {
        if current.iter().map(PathBuf::as_path).eq(ed.projects.roots()) {
            return false;
        }
        *current = project_roots(ed);
        true
    });
}

/// Line numbers are zero-based. Returns whether a connection accepted the mention.
pub fn at_mention(ed: &Editor, session: SessionId, path: &Path, lines: Option<(u32, u32)>) -> bool {
    let Some(server) = server(ed) else {
        return false;
    };
    let Some(params) = mcp::mention_params(path, lines) else {
        return false;
    };
    let mut sent = false;
    for conn in server
        .0
        .placed(ed)
        .values()
        .filter(|c| c.session == Some(session))
    {
        sent |= conn.peer.try_notify(mcp::AT_MENTIONED, &params).is_ok();
    }
    sent
}

pub fn connected(ed: &Editor, session: SessionId) -> bool {
    server(ed).is_some_and(|s| s.0.placed(ed).values().any(|c| c.session == Some(session)))
}

pub fn sharing(ed: &Editor, project: &Path) -> bool {
    server(ed).is_none_or(|s| !s.0.unshared.read().contains(project))
}

pub fn set_sharing(ed: &Editor, project: &Path, on: bool) {
    let Some(server) = server(ed) else {
        return;
    };
    let shared = &server.0;
    if on {
        shared.unshared.write().remove(project);
        for conn in shared
            .conns
            .lock()
            .values_mut()
            .filter(|c| c.project.as_deref() == Some(project))
        {
            conn.last_selection = None;
        }
        shared.selection.notify_one();
        return;
    }
    shared.unshared.write().insert(project.to_path_buf());
    // An empty selection without a file clears Claude's context.
    let cleared = json!({ "selection": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } } });
    for (&id, conn) in shared.conns.lock().iter_mut() {
        if conn.project.as_deref() == Some(project) {
            conn.last_selection = None;
            if conn.clearing || conn.peer.try_notify(mcp::SELECTION_CHANGED, &cleared).is_ok() {
                continue;
            }
            // A resumed share waits behind this clear even if the writer is still backlogged.
            conn.clearing = true;
            let peer = conn.peer.clone();
            let pending = Arc::clone(shared);
            let empty = cleared.clone();
            shared.rt.spawn(async move {
                let _ = peer.notify(mcp::SELECTION_CHANGED, &empty).await;
                if let Some(conn) = pending.conns.lock().get_mut(&id) {
                    conn.clearing = false;
                }
                pending.selection.notify_one();
            });
        }
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_connection(h: &mut ned_app::headless::Harness) -> (Arc<Shared>, Conn, tokio::io::DuplexStream) {
        use ned_rpc::{Unhandled, framing::ndjson};
        let shared = h.update(|cx| {
            let shared = configure(
                cx,
                IdeOptions {
                    lock_dir: None,
                    export: false,
                },
            )
            .expect("IDE");
            cx.editor().ext.insert(IdeServer(shared.clone()));
            shared
        });
        let (output, writer) = tokio::io::duplex(1);
        let limits = Limits {
            queue_messages: 1,
            ..Limits::API
        };
        let peer = Peer::start(
            &shared.rt,
            PeerConfig::new("test", Dialect::MCP, limits),
            futures_util::stream::pending(),
            ndjson::writer(writer),
            Unhandled,
        );
        let conn = Conn::new(peer.clone(), Arc::new(shared.roles.register_caller(None, None)));
        (shared, conn, output)
    }

    #[test]
    fn a_selection_clear_waits_behind_a_full_queue_and_only_resets_its_project() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt};
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        let (shared, mut conn, mut output) = test_connection(&mut h);
        let peer = conn.peer.clone();
        let project = h.path("one");
        conn.project = Some(project.clone());
        conn.last_selection = Some("selection".into());
        shared.conns.lock().insert(1, conn);
        let other = h.path("two");
        h.update(|cx| set_sharing(cx.editor(), &other, true));
        assert!(shared.conns.lock()[&1].last_selection.is_some());

        // Reading just one byte keeps the writer from draining the queue.
        peer.try_notify("first", &json!({})).expect("first message");
        let done = std::rc::Rc::new(std::cell::Cell::new(false));
        let received = done.clone();
        h.run("read IDE notifications", move |core| async move {
            output.read_u8().await.expect("writer");
            peer.try_notify("second", &json!({})).expect("fill queue");
            core.update(|cx| set_sharing(cx.editor(), &project, false))
                .expect("editor");
            assert!(shared.conns.lock()[&1].clearing);
            let mut lines = tokio::io::BufReader::new(output).lines();
            for method in ["first", "second", mcp::SELECTION_CHANGED] {
                let line = lines.next_line().await.expect("line").expect("still connected");
                assert!(line.contains(method), "{line}");
            }
            peer.close();
            received.set(true);
        });
        h.wait_for(|_| done.get(), Duration::from_secs(5))
            .expect("selection cleared");
    }
}
