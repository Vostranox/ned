// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(dead_code, reason = "each test binary uses a different part of the helpers")]
#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use ned_base::CancelToken;
use ned_rpc::framing::{content_length, ndjson};
use ned_rpc::{Incoming, Limits, Notification, Peer, PeerConfig, RawJson, Reply, Request, RpcError};
use serde_json::Value;
use tokio::io::{AsyncWriteExt, DuplexStream, ReadHalf, WriteHalf};
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio_util::bytes::Bytes;
use tokio_util::codec::{Decoder, FramedRead};

pub const PATIENCE: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Framing {
    ContentLength,
    Ndjson,
}

/// A pipe big enough that no test fills it unless it means to.
const PIPE: usize = 1 << 20;

pub fn peer_on(stream: DuplexStream, framing: Framing, config: PeerConfig, handler: impl Incoming) -> Peer {
    let (input, output) = tokio::io::split(stream);
    let runtime = Handle::current();
    match framing {
        Framing::ContentLength => Peer::start(
            &runtime,
            config.clone(),
            content_length::reader(input, &config.limits),
            content_length::writer(output),
            handler,
        ),
        Framing::Ndjson => Peer::start(
            &runtime,
            config.clone(),
            ndjson::reader(input, &config.limits),
            ndjson::writer(output),
            handler,
        ),
    }
}

pub fn pair(framing: Framing, config: PeerConfig, left: impl Incoming, right: impl Incoming) -> (Peer, Peer) {
    let (a, b) = tokio::io::duplex(PIPE);
    let named = |name: &str| {
        let mut named = config.clone();
        named.name = name.into();
        named
    };
    (
        peer_on(a, framing, named("left"), left),
        peer_on(b, framing, named("right"), right),
    )
}

pub fn with_raw(framing: Framing, config: PeerConfig, handler: impl Incoming) -> (Peer, Raw) {
    with_raw_pipe(framing, config, handler, PIPE)
}

pub fn with_raw_pipe(
    framing: Framing,
    config: PeerConfig,
    handler: impl Incoming,
    capacity: usize,
) -> (Peer, Raw) {
    let (a, b) = tokio::io::duplex(capacity);
    let peer = peer_on(a, framing, config, handler);
    (peer, Raw::new(b, framing))
}

pub struct Raw {
    frames: FramedRead<ReadHalf<DuplexStream>, RawDecoder>,
    output: WriteHalf<DuplexStream>,
    framing: Framing,
}

pub enum RawDecoder {
    ContentLength(content_length::ContentLengthDecoder),
    Ndjson(ndjson::NdjsonDecoder),
}

impl Decoder for RawDecoder {
    type Item = Bytes;
    type Error = ned_rpc::FrameError;

    fn decode(&mut self, src: &mut tokio_util::bytes::BytesMut) -> Result<Option<Bytes>, Self::Error> {
        match self {
            RawDecoder::ContentLength(decoder) => decoder.decode(src),
            RawDecoder::Ndjson(decoder) => decoder.decode(src),
        }
    }
}

impl Raw {
    pub fn new(stream: DuplexStream, framing: Framing) -> Self {
        let (input, output) = tokio::io::split(stream);
        let decoder = match framing {
            Framing::ContentLength => {
                RawDecoder::ContentLength(content_length::ContentLengthDecoder::new(usize::MAX))
            }
            Framing::Ndjson => RawDecoder::Ndjson(ndjson::NdjsonDecoder::new(usize::MAX)),
        };
        Self {
            frames: FramedRead::new(input, decoder),
            output,
            framing,
        }
    }

    pub async fn recv(&mut self) -> Option<Value> {
        let frame = tokio::time::timeout(PATIENCE, self.frames.next())
            .await
            .expect("the peer writes in time")?
            .expect("the peer writes well-formed frames");
        Some(serde_json::from_slice(&frame).expect("the peer writes JSON"))
    }

    pub async fn expect(&mut self) -> Value {
        self.recv().await.expect("a message")
    }

    pub async fn send(&mut self, text: &str) {
        assert!(self.offer(text).await, "the pipe takes the message");
    }

    pub async fn offer(&mut self, text: &str) -> bool {
        let framed = match self.framing {
            Framing::ContentLength => format!("Content-Length: {}\r\n\r\n{text}", text.len()),
            Framing::Ndjson => format!("{text}\n"),
        };
        self.output.write_all(framed.as_bytes()).await.is_ok() && self.output.flush().await.is_ok()
    }

    pub async fn shutdown(&mut self) {
        self.output.shutdown().await.expect("the pipe shuts down");
    }
}

/// The method of a dropped request and whether it was cancelled.
#[derive(Debug, PartialEq)]
pub struct Dropped(pub String, pub bool);

#[derive(Clone)]
pub struct Script {
    events: mpsc::UnboundedSender<Dropped>,
    arrivals: std::sync::Arc<AtomicUsize>,
}

impl Script {
    pub fn new() -> (Script, mpsc::UnboundedReceiver<Dropped>) {
        let (events, seen) = mpsc::unbounded_channel();
        let script = Script {
            events,
            arrivals: std::sync::Arc::default(),
        };
        (script, seen)
    }

    pub fn arrivals(&self) -> usize {
        self.arrivals.load(Ordering::Relaxed)
    }
}

/// Early returns through `?` also drop the future without `finish`.
struct DropWatch {
    method: String,
    cancel: CancelToken,
    events: mpsc::UnboundedSender<Dropped>,
    finished: bool,
}

impl DropWatch {
    fn finish(&mut self) {
        self.finished = true;
    }
}

impl Drop for DropWatch {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self
                .events
                .send(Dropped(self.method.clone(), self.cancel.is_cancelled()));
        }
    }
}

impl Incoming for Script {
    fn request(&self, _peer: &Peer, request: Request, cancel: CancelToken) -> BoxFuture<'static, Reply> {
        self.arrivals.fetch_add(1, Ordering::Relaxed);
        let mut watch = DropWatch {
            method: request.method.clone(),
            cancel,
            events: self.events.clone(),
            finished: false,
        };
        Box::pin(async move {
            let reply = match request.method.as_str() {
                "echo" => Ok(request.params.clone().unwrap_or_else(RawJson::null)),
                "grow" => {
                    let length: usize = request.params()?;
                    RawJson::encode(&"x".repeat(length)).map_err(RpcError::internal)
                }
                "sleep" => {
                    let ms: u64 = request.params()?;
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                    RawJson::encode(&ms).map_err(RpcError::internal)
                }
                "hang" => std::future::pending().await,
                "fail" => Err(RpcError::new(ned_base::ErrorKind::NotFound, "no such thing")),
                "panic" => panic!("scripted panic"),
                other => Err(RpcError::method_not_found(other)),
            };
            watch.finish();
            reply
        })
    }

    fn notification(&self, _peer: &Peer, _notification: Notification) -> BoxFuture<'static, ()> {
        Box::pin(std::future::ready(()))
    }
}

pub async fn until(what: &str, done: impl Fn() -> bool) {
    let waited = tokio::time::timeout(PATIENCE, async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
    assert!(waited.is_ok(), "never happened: {what}");
}

pub fn config(dialect: ned_rpc::Dialect, limits: Limits) -> PeerConfig {
    PeerConfig::new("test", dialect, limits)
}
