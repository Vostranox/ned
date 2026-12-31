// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod support;

use futures_util::{SinkExt, StreamExt};
use ned_rpc::framing::ws_text;
use ned_rpc::{CloseReason, Dialect, Limits, Peer, PeerConfig};
use serde_json::{Value, json};
use support::{Dropped, PATIENCE, Script, until};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Handle;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tokio_util::bytes::Bytes;

type Seen = tokio::sync::mpsc::UnboundedReceiver<Dropped>;

async fn serve(limits: Limits) -> (Peer, WebSocketStream<MaybeTlsStream<TcpStream>>, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a loopback port");
    let address = listener.local_addr().expect("the port's address");
    let accepted = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.expect("the client connects");
        tokio_tungstenite::accept_async(socket)
            .await
            .expect("the handshake succeeds")
    });
    let (client, _) = tokio_tungstenite::connect_async(format!("ws://{address}/"))
        .await
        .expect("the client's handshake succeeds");
    let socket = accepted.await.expect("the accepting task ends");
    let (input, output) = ws_text::split(socket, &limits);
    let (script, seen) = Script::new();
    let config = PeerConfig::new("ide", Dialect::MCP, limits);
    let server = Peer::start(&Handle::current(), config, input, output, script);
    (server, client, seen)
}

#[tokio::test]
async fn pings_are_answered_binary_messages_read_and_large_ones_refused() {
    let limits = Limits {
        max_message: 128,
        ..Limits::API
    };
    let (server, mut client, _seen) = serve(limits).await;
    client
        .send(Message::Ping(Bytes::from_static(b"hi")))
        .await
        .unwrap();
    let pong = timeout(PATIENCE, client.next()).await.unwrap().unwrap().unwrap();
    assert_eq!(pong, Message::Pong(Bytes::from_static(b"hi")));

    let request = json!({"jsonrpc": "2.0", "id": 1, "method": "echo", "params": [1]}).to_string();
    client
        .send(Message::Binary(request.into_bytes().into()))
        .await
        .unwrap();
    let Message::Text(answer) = timeout(PATIENCE, client.next()).await.unwrap().unwrap().unwrap() else {
        panic!("answers are text messages");
    };
    let answer: Value = serde_json::from_str(answer.as_str()).unwrap();
    assert_eq!(answer, json!({"jsonrpc": "2.0", "id": 1, "result": [1]}));

    client.send(Message::text("x".repeat(200))).await.unwrap();
    let Message::Text(refusal) = timeout(PATIENCE, client.next()).await.unwrap().unwrap().unwrap() else {
        panic!("the refusal is a text message");
    };
    let refusal: Value = serde_json::from_str(refusal.as_str()).unwrap();
    assert_eq!(refusal["error"]["data"]["kind"], "too_large");
    let closing = timeout(PATIENCE, client.next()).await.unwrap();
    assert!(
        matches!(closing, Some(Ok(Message::Close(_))) | None),
        "then the server closes: {closing:?}"
    );
    assert_eq!(server.closed().await, CloseReason::TooLarge { limit: 128 });
}

#[tokio::test]
async fn a_client_that_closes_the_socket_ends_its_requests() {
    let (server, mut client, mut seen) = serve(Limits::API).await;
    let request = json!({"jsonrpc": "2.0", "id": 1, "method": "hang"}).to_string();
    client.send(Message::text(request)).await.unwrap();
    until("the request runs", || server.running() == 1).await;
    client.close(None).await.unwrap();
    let dropped = timeout(PATIENCE, seen.recv()).await.unwrap().unwrap();
    assert_eq!(dropped, Dropped("hang".into(), true), "no answer can reach it");
    assert_eq!(
        timeout(PATIENCE, server.closed()).await.unwrap(),
        CloseReason::Eof
    );
}
