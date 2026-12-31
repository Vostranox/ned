// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Socket client for a running editor. Connect inside a Tokio runtime.
//! Long Unix socket paths and macOS launches without an XDG runtime directory use
//! `<temp dir>/<app>-<uid>`. Windows uses a named pipe.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use ned_base::{CancelToken, ErrorKind, Kinded};
use ned_platform::dirs::Dirs;
use ned_platform::ipc::{self, Endpoint, instance};
use ned_rpc::framing::ndjson;
use ned_rpc::{
    Dialect, Incoming, Limits, Notification, Peer, PeerConfig, PeerError, RawJson, Reply, Request, RpcError,
};
use parking_lot::Mutex;
use tokio::sync::mpsc;

use crate::events::{EVENT, EVENTS_LOST, EventParams, EventsLostParams};
use crate::methods::{
    Empty, EventsSubscribe, EventsUnsubscribe, Initialize, InitializeParams, Method, NotUnicode,
    SubscribeParams, UnsubscribeParams,
};

/// Children inherit their hosting editor's endpoint.
pub const SOCKET_ENV: &str = "NED_SOCKET";

/// The variable binding a client to a terminal's or an agent's grant.
pub const TOKEN_ENV: &str = "NED_TOKEN";

pub fn endpoint(instance: Option<&str>) -> Option<Endpoint> {
    let dirs = Dirs::from_env().ok()?;
    let dir = instance::socket_dir(dirs.runtime(), dirs.app());
    Some(instance::endpoint(&dir, instance.unwrap_or(instance::PRIMARY)))
}

pub fn resolve_endpoint(explicit: Option<&Endpoint>) -> Option<Endpoint> {
    explicit
        .cloned()
        .or_else(|| {
            std::env::var_os(SOCKET_ENV)
                .filter(|v| !v.is_empty())
                .map(Endpoint::named)
        })
        .or_else(|| endpoint(None))
}

#[derive(Debug)]
pub enum ClientError {
    NotRunning(Endpoint),
    Io(io::Error),
    WorkingDirectory(io::Error),
    Peer(PeerError),
    Path(NotUnicode),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientError::NotRunning(endpoint) => write!(f, "no editor listens on {endpoint}"),
            ClientError::Io(err) => write!(f, "the editor's socket: {err}"),
            ClientError::WorkingDirectory(err) => write!(f, "cannot get the working directory: {err}"),
            ClientError::Peer(err) => write!(f, "{err}"),
            ClientError::Path(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for ClientError {}

impl Kinded for ClientError {
    fn kind(&self) -> ErrorKind {
        match self {
            ClientError::NotRunning(_) => ErrorKind::NotFound,
            ClientError::Io(_) | ClientError::WorkingDirectory(_) => ErrorKind::Io,
            ClientError::Peer(err) => err.kind(),
            ClientError::Path(_) => ErrorKind::InvalidArgument,
        }
    }
}

impl From<NotUnicode> for ClientError {
    fn from(err: NotUnicode) -> Self {
        ClientError::Path(err)
    }
}

impl ClientError {
    pub fn remote(&self) -> Option<&RpcError> {
        match self {
            ClientError::Peer(PeerError::Remote(err)) => Some(err),
            _ => None,
        }
    }
}

/// A package can name its own event `events.lost`. Only the kind distinguishes a loss.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WireEventKind {
    Event,
    /// Ends the subscription.
    Lost,
}

impl WireEventKind {
    pub fn name(self) -> &'static str {
        match self {
            WireEventKind::Event => "event",
            WireEventKind::Lost => "lost",
        }
    }
}

#[derive(Clone, Debug)]
pub struct WireEvent {
    pub kind: WireEventKind,
    /// Its sequence number (resume with `since` = this); for a loss, the first event missed.
    pub seq: u64,
    pub name: String,
    pub params: RawJson,
}

#[derive(Default)]
struct Inbox {
    streams: HashMap<u64, mpsc::UnboundedSender<WireEvent>>,
    // Replay can precede the reply that tells us which stream owns it.
    opening: usize,
    early: HashMap<u64, Vec<WireEvent>>,
    closed: bool,
}

impl Inbox {
    fn deliver(&mut self, id: u64, event: WireEvent) {
        if let Some(tx) = self.streams.get(&id) {
            let lost = event.kind == WireEventKind::Lost;
            if tx.send(event).is_err() || lost {
                self.streams.remove(&id);
            }
        } else if self.opening > 0 {
            self.early.entry(id).or_default().push(event);
        }
    }
}

/// Discard unmatched replay even if the request is cancelled or refused.
struct Opening<'a>(&'a Mutex<Inbox>);

impl Drop for Opening<'_> {
    fn drop(&mut self) {
        let mut inbox = self.0.lock();
        inbox.opening -= 1;
        if inbox.opening == 0 {
            inbox.early.clear();
        }
    }
}

struct Handler(Arc<Mutex<Inbox>>);

impl Drop for Handler {
    fn drop(&mut self) {
        let mut inbox = self.0.lock();
        inbox.closed = true;
        inbox.streams.clear();
    }
}

impl Incoming for Handler {
    fn request(&self, _peer: &Peer, request: Request, _cancel: CancelToken) -> BoxFuture<'static, Reply> {
        let method = request.method;
        Box::pin(async move { Err(RpcError::method_not_found(&method)) })
    }

    fn notification(&self, _peer: &Peer, notification: Notification) -> BoxFuture<'static, ()> {
        let (id, event) = match notification.method.as_str() {
            EVENT => {
                let Ok(p) = notification.params::<EventParams>() else {
                    return Box::pin(async {});
                };
                (
                    p.subscription,
                    WireEvent {
                        kind: WireEventKind::Event,
                        seq: p.seq,
                        name: p.name,
                        params: RawJson::encode(&p.params).unwrap_or_else(|_| RawJson::null()),
                    },
                )
            }
            EVENTS_LOST => {
                let Ok(p) = notification.params::<EventsLostParams>() else {
                    return Box::pin(async {});
                };
                (
                    p.subscription,
                    WireEvent {
                        kind: WireEventKind::Lost,
                        seq: p.next_expected,
                        name: EVENTS_LOST.to_owned(),
                        params: RawJson::encode(&p).unwrap_or_else(|_| RawJson::null()),
                    },
                )
            }
            _ => return Box::pin(async {}),
        };
        self.0.lock().deliver(id, event);
        Box::pin(async {})
    }
}

pub struct Client {
    peer: Peer,
    inbox: Arc<Mutex<Inbox>>,
    runtime: tokio::runtime::Handle,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("closed", &self.peer.is_closed())
            .finish()
    }
}

impl Client {
    pub async fn connect(endpoint: &Endpoint) -> Result<Client, ClientError> {
        let stream = ipc::connect(endpoint).await.map_err(|err| match err.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
                ClientError::NotRunning(endpoint.clone())
            }
            _ => ClientError::Io(err),
        })?;
        let (reader, writer) = stream.into_split();
        Ok(Self::start(reader, writer))
    }

    #[cfg(test)]
    pub(crate) fn test_pipe() -> (Self, tokio::io::DuplexStream) {
        let (client, server) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(client);
        (Self::start(reader, writer), server)
    }

    fn start(
        reader: impl tokio::io::AsyncRead + Unpin + Send + 'static,
        writer: impl tokio::io::AsyncWrite + Unpin + Send + 'static,
    ) -> Self {
        let limits = Limits::API;
        let config = PeerConfig::new("ned-api client", Dialect::NED_API, limits);
        let inbox = Arc::new(Mutex::new(Inbox::default()));
        let runtime = tokio::runtime::Handle::current();
        let peer = Peer::start(
            &runtime,
            config,
            ndjson::reader(reader, &limits),
            ndjson::writer(writer),
            Handler(Arc::clone(&inbox)),
        );
        Client { peer, inbox, runtime }
    }

    /// Bind the connection to the caller's `NED_TOKEN` grant when present.
    pub async fn connect_as_caller(endpoint: &Endpoint) -> Result<Client, ClientError> {
        let client = Client::connect(endpoint).await?;
        if let Some(token) = std::env::var(TOKEN_ENV).ok().filter(|t| !t.is_empty()) {
            let params = InitializeParams {
                token: Some(token),
                ..InitializeParams::default()
            };
            client.request::<Initialize>(&params).await?;
        }
        Ok(client)
    }

    pub async fn call(&self, method: &str, params: Option<RawJson>) -> Result<RawJson, ClientError> {
        self.peer
            .request_raw(method, params, &CancelToken::never())
            .await
            .map_err(ClientError::Peer)
    }

    pub async fn request<M: Method>(&self, params: &M::Params) -> Result<M::Result, ClientError> {
        let params = RawJson::encode(params).map_err(ClientError::Peer)?;
        let result = self.call(M::NAME, Some(params)).await?;
        result
            .decode()
            .map_err(|err| ClientError::Peer(PeerError::Decode(err)))
    }

    /// `since` is the last sequence number seen. `None` selects only new events.
    pub async fn events(&self, since: Option<u64>) -> Result<Events, ClientError> {
        self.subscribe(since, Vec::new()).await
    }

    pub async fn subscribe(&self, since: Option<u64>, names: Vec<String>) -> Result<Events, ClientError> {
        self.inbox.lock().opening += 1;
        let _opening = Opening(&self.inbox);
        let started = self
            .request::<EventsSubscribe>(&SubscribeParams { since, names })
            .await?;
        let id = started.subscription;
        let (tx, rx) = mpsc::unbounded_channel();
        let mut inbox = self.inbox.lock();
        inbox.streams.insert(id, tx);
        if let Some(early) = inbox.early.remove(&id) {
            for event in early {
                inbox.deliver(id, event);
            }
        }
        if inbox.closed {
            inbox.streams.remove(&id);
        }
        Ok(Events {
            next_seq: since.unwrap_or(started.seq).saturating_add(1),
            rx,
            id,
            inbox: Arc::clone(&self.inbox),
            peer: self.peer.clone(),
            runtime: self.runtime.clone(),
        })
    }

    pub fn is_closed(&self) -> bool {
        self.peer.is_closed()
    }

    pub async fn closed(&self) -> ClientError {
        ClientError::Peer(PeerError::Closed(self.peer.closed().await))
    }

    pub fn close(&self) {
        self.peer.close();
    }
}

/// A subscription to the event ring. Dropping it ends the subscription on the editor too.
pub struct Events {
    next_seq: u64,
    rx: mpsc::UnboundedReceiver<WireEvent>,
    id: u64,
    inbox: Arc<Mutex<Inbox>>,
    peer: Peer,
    runtime: tokio::runtime::Handle,
}

impl Drop for Events {
    fn drop(&mut self) {
        self.inbox.lock().streams.remove(&self.id);
        // A stream may be dropped outside any runtime, so unsubscribe on the connection's runtime.
        // Closing the connection already ends its subscriptions on the server.
        if self.peer.is_closed() {
            return;
        }
        let peer = self.peer.clone();
        let params = UnsubscribeParams {
            subscription: self.id,
        };
        self.runtime.spawn(async move {
            // A subscription the editor already ended (after `events.lost`) answers `not_found`.
            let _ = peer
                .request::<_, Empty>(EventsUnsubscribe::NAME, &params, &CancelToken::never())
                .await;
        });
    }
}

impl Events {
    pub async fn next(&mut self) -> Option<WireEvent> {
        let event = self.rx.recv().await?;
        // After a loss the subscription still expects the first event it missed.
        self.next_seq = match event.kind {
            WireEventKind::Lost => event.seq,
            WireEventKind::Event => event.seq.saturating_add(1),
        };
        Some(event)
    }

    pub fn next_seq(&self) -> u64 {
        self.next_seq
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    async fn subscribe(client: &Client, server: &mut tokio::io::DuplexStream, id: u64) -> Events {
        let respond = async {
            let mut line = String::new();
            BufReader::new(&mut *server).read_line(&mut line).await.unwrap();
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            let replay = serde_json::json!({"jsonrpc":"2.0","method":"event",
                "params":{"subscription":id,"seq":id,"name":"buffer.saved","params":{}}});
            let reply = serde_json::json!({"jsonrpc":"2.0","id":request["id"],
                "result":{"subscription":id,"seq":id}});
            server
                .write_all(format!("{replay}\n{reply}\n").as_bytes())
                .await
                .unwrap();
        };
        let (events, ()) = tokio::join!(client.events(Some(u64::MAX)), respond);
        let events = events.unwrap();
        assert_eq!(events.next_seq(), u64::MAX);
        events
    }

    async fn next(events: &mut Events) -> Option<WireEvent> {
        tokio::time::timeout(std::time::Duration::from_secs(2), events.next())
            .await
            .expect("event or EOF")
    }

    #[tokio::test]
    async fn a_refused_second_subscription_leaves_the_first_open() {
        let (client, mut server) = Client::test_pipe();
        let mut first = subscribe(&client, &mut server, 1).await;
        let refuse = async {
            let mut line = String::new();
            BufReader::new(&mut server).read_line(&mut line).await.unwrap();
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            let error = serde_json::json!({"jsonrpc":"2.0","id":request["id"],
                "error":{"code":-32602,"message":"invalid subscription"}});
            server.write_all(format!("{error}\n").as_bytes()).await.unwrap();
        };
        let (refused, ()) = tokio::join!(client.events(None), refuse);
        assert!(refused.is_err());
        let event = serde_json::json!({"jsonrpc":"2.0","method":"event",
            "params":{"subscription":1,"seq":2,"name":"buffer.saved","params":{}}});
        server.write_all(format!("{event}\n").as_bytes()).await.unwrap();
        assert_eq!(next(&mut first).await.unwrap().seq, 1);
        assert_eq!(next(&mut first).await.unwrap().seq, 2);
    }

    #[tokio::test]
    async fn replies_replay_and_loss_stay_with_their_subscription() {
        let (client, mut server) = Client::test_pipe();
        let mut first = subscribe(&client, &mut server, 1).await;
        let mut second = subscribe(&client, &mut server, u64::MAX).await;
        let loss = serde_json::json!({"jsonrpc":"2.0","method":"events.lost",
            "params":{"subscription":1,"next_expected":4,"oldest_available":8}});
        server.write_all(format!("{loss}\n").as_bytes()).await.unwrap();
        assert_eq!(next(&mut first).await.unwrap().seq, 1);
        assert_eq!(next(&mut first).await.unwrap().seq, 4);
        assert!(next(&mut first).await.is_none());
        assert_eq!(next(&mut second).await.unwrap().seq, u64::MAX);
        assert_eq!(second.next_seq(), u64::MAX);
        assert!(!second.rx.is_closed());
    }

    #[tokio::test]
    async fn an_event_named_like_the_loss_notice_does_not_end_the_stream() {
        let (client, mut server) = Client::test_pipe();
        let mut events = subscribe(&client, &mut server, 1).await;
        next(&mut events).await.unwrap();
        let imitation = serde_json::json!({"jsonrpc":"2.0","method":"event",
            "params":{"subscription":1,"seq":2,"name":"events.lost",
                "params":{"subscription":1,"next_expected":9,"oldest_available":9}}});
        let loss = serde_json::json!({"jsonrpc":"2.0","method":"events.lost",
            "params":{"subscription":1,"next_expected":3,"oldest_available":8}});
        server
            .write_all(format!("{imitation}\n{loss}\n").as_bytes())
            .await
            .unwrap();
        let event = next(&mut events).await.unwrap();
        assert_eq!((event.kind, event.seq), (WireEventKind::Event, 2));
        assert_eq!(events.next_seq(), 3);
        let event = next(&mut events).await.expect("the stream goes on");
        assert_eq!((event.kind, event.seq), (WireEventKind::Lost, 3));
        assert!(next(&mut events).await.is_none());
    }

    #[test]
    fn dropping_a_stream_ends_its_subscription_on_the_editor() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for (inside, id) in [(true, 7), (false, 9)] {
            let (client, mut server, events) = runtime.block_on(async {
                let (client, mut server) = Client::test_pipe();
                let events = subscribe(&client, &mut server, id).await;
                (client, server, events)
            });
            if inside {
                runtime.block_on(async { drop(events) });
            } else {
                drop(events);
            }
            let mut line = String::new();
            runtime.block_on(async {
                let mut reader = BufReader::new(&mut server);
                tokio::time::timeout(std::time::Duration::from_secs(2), reader.read_line(&mut line))
                    .await
                    .unwrap_or_else(|_| panic!("no unsubscribe after drop inside runtime = {inside}"))
                    .unwrap();
            });
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(
                request["method"], "events.unsubscribe",
                "inside runtime = {inside}"
            );
            assert_eq!(request["params"]["subscription"], id, "inside runtime = {inside}");
            drop(client);
        }
    }
}
