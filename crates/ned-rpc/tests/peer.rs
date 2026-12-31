// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

mod support;

use std::future;
use std::sync::{Arc, Mutex, PoisonError};

use futures_util::future::BoxFuture;
use lsp_types::{Hover, HoverContents, MarkedString};
use ned_base::{CancelToken, ErrorKind, Kinded};
use ned_rpc::{
    CloseReason, Dialect, Incoming, Limits, Notification, Peer, PeerError, RawJson, Reply, Request, RpcError,
    Unhandled,
};
use serde_json::{Value, json};
use support::{Dropped, Framing, PATIENCE, Script, config, pair, until, with_raw};
use tokio::sync::oneshot;
use tokio::time::timeout;
use tokio_util::bytes::Bytes;

const BOTH: [Framing; 2] = [Framing::ContentLength, Framing::Ndjson];

#[tokio::test]
async fn a_nested_raw_value_keeps_each_notification_on_one_line() {
    let (peer, mut raw) = with_raw(Framing::Ndjson, config(Dialect::NED_API, Limits::API), Unhandled);
    let pretty = RawJson::parse(Bytes::from_static(b"{\n  \"a\": [1,\n 2]\n}")).unwrap();
    let params = [pretty];
    peer.notify("typed", &params).await.unwrap();
    let encoded = RawJson::encode(&params).unwrap();
    peer.notify_raw("raw", Some(encoded)).await.unwrap();
    peer.close();
    for method in ["typed", "raw"] {
        assert_eq!(
            raw.expect().await,
            json!({"jsonrpc": "2.0", "method": method, "params": [{"a": [1, 2]}]})
        );
    }
    assert_eq!(raw.recv().await, None);
}

#[tokio::test]
async fn a_null_error_preserves_the_hover_result_in_either_order() {
    let (client, mut raw) = with_raw(
        Framing::ContentLength,
        config(Dialect::LSP, Limits::LSP),
        Unhandled,
    );
    let never = CancelToken::never();
    let params = RawJson::encode(&json!({
        "textDocument": {"uri":"file:///main.rs"}, "position": {"line":0, "character":1}
    }))
    .unwrap();
    for text in [
        r#"{"id":1,"result":{"contents":"fn main()"},"error":null}"#,
        r#"{"result":{"contents":"fn main()"},"error":null,"id":2}"#,
    ] {
        let pending = client
            .enqueue_request("textDocument/hover", Some(params.clone()), &never)
            .await
            .unwrap();
        assert_eq!(raw.expect().await["method"], "textDocument/hover");
        raw.send(text).await;
        let reply = timeout(PATIENCE, pending.receive(&never)).await.unwrap().unwrap();
        let hover = reply.decode::<Option<Hover>>(&never).await.unwrap().unwrap();
        assert_eq!(
            hover.contents,
            HoverContents::Scalar(MarkedString::String("fn main()".into()))
        );
    }
}

#[tokio::test]
async fn a_reply_that_also_names_a_method_runs_no_handler_on_either_path() {
    let (script, _seen) = Script::new();
    let (client, mut raw) = with_raw(Framing::Ndjson, config(Dialect::LSP, Limits::LSP), script.clone());
    let never = CancelToken::never();
    // Within the head probe's 256 bytes, then pushed past it by padding: both read the same.
    for pad in ["", &" ".repeat(300)] {
        let pending = client.enqueue_request("ask", None, &never).await.unwrap();
        let id = raw.expect().await["id"].clone();
        let mixed = json!({"id": id, "result": 1, "method": "echo", "params": [1]});
        raw.send(&format!("{pad}{mixed}")).await;
        let reply = timeout(PATIENCE, pending.receive(&never)).await.unwrap().unwrap();
        let error = reply.raw(&never).await.unwrap_err();
        assert!(
            matches!(error, PeerError::Remote(ref e) if e.code == -32600),
            "{pad:?}: {error}"
        );
    }
    assert_eq!(script.arrivals(), 0);
}

#[tokio::test]
async fn a_reply_with_a_repeated_id_fails_its_caller_instead_of_leaving_it_waiting() {
    let (script, _seen) = Script::new();
    let (client, mut raw) = with_raw(Framing::Ndjson, config(Dialect::LSP, Limits::LSP), script.clone());
    let never = CancelToken::never();
    // Push the ID past the 256-byte probe to exercise full parsing too.
    let pad = " ".repeat(300);
    let shapes: [&dyn Fn(i64) -> String; 5] = [
        &|id| format!(r#"{{"id":{id},"id":{id},"result":42}}"#),
        &|id| format!(r#"{pad}{{"id":{id},"result":42,"id":{id}}}"#),
        &|id| format!(r#"{{"id":{id},"result":1,"result":2}}"#),
        &|id| format!(r#"{{"id":{id},"result":42,"method":"echo","id":{id}}}"#),
        &|id| format!(r#"{pad}{{"id":{id},"result":42,"method":"echo","id":{id}}}"#),
    ];
    for shape in shapes {
        let pending = client.enqueue_request("ask", None, &never).await.unwrap();
        let id = raw.expect().await["id"].as_i64().unwrap();
        raw.send(&shape(id)).await;
        let reply = timeout(PATIENCE, pending.receive(&never)).await.unwrap().unwrap();
        assert!(reply.raw(&never).await.is_err());
        assert_eq!(client.waiting(), 0);
    }
    assert_eq!(script.arrivals(), 0);
}

#[tokio::test]
async fn cancelling_a_request_tells_the_remote_and_drops_its_handler() {
    for (dialect, method, field) in [
        (Dialect::LSP, "$/cancelRequest", "id"),
        (Dialect::NED_API, "$/cancel_request", "id"),
        (Dialect::ACP, "$/cancel_request", "requestId"),
        (Dialect::MCP, "notifications/cancelled", "requestId"),
    ] {
        let (script, mut seen) = Script::new();
        let (client, server) = pair(Framing::Ndjson, config(dialect, Limits::API), Unhandled, script);
        let tok = CancelToken::detached();
        let hang = client.request::<_, Value>("hang", &(), &tok);
        let canceller = async {
            until("the request runs", || server.running() == 1).await;
            tok.cancel();
        };
        let (outcome, ()) = tokio::join!(hang, canceller);
        assert!(matches!(outcome, Err(PeerError::Cancelled)), "{dialect:?}");
        let event = timeout(PATIENCE, seen.recv()).await.unwrap().unwrap();
        assert_eq!(event, Dropped("hang".into(), true), "{method}");
        assert_eq!(client.waiting(), 0);

        let (client, mut raw) = with_raw(Framing::Ndjson, config(dialect, Limits::API), Unhandled);
        let tok = CancelToken::detached();
        let hang = client.request::<_, Value>("hang", &(), &tok);
        let observer = async {
            let request = raw.expect().await;
            tok.cancel();
            (request, raw.expect().await)
        };
        let (outcome, (request, cancel)) = tokio::join!(hang, observer);
        assert!(matches!(outcome, Err(PeerError::Cancelled)));
        assert_eq!(cancel["method"], method);
        assert_eq!(
            cancel["params"][field], request["id"],
            "{method} names the request by {field}"
        );
    }
}

#[derive(Clone, Default)]
struct Deferred(Arc<Mutex<Option<oneshot::Sender<RawJson>>>>);

impl Incoming for Deferred {
    fn request(&self, _peer: &Peer, _request: Request, _cancel: CancelToken) -> BoxFuture<'static, Reply> {
        let (reply, replied) = oneshot::channel();
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(reply);
        Box::pin(async move { replied.await.map_err(RpcError::internal) })
    }

    fn notification(&self, _peer: &Peer, _notification: Notification) -> BoxFuture<'static, ()> {
        Box::pin(future::ready(()))
    }
}

#[tokio::test]
async fn a_reply_ready_when_the_cancel_comes_is_still_sent() {
    let core = Deferred::default();
    let (_server, mut raw) = with_raw(
        Framing::Ndjson,
        config(Dialect::NED_API, Limits::API),
        core.clone(),
    );
    raw.send(r#"{"jsonrpc":"2.0","id":1,"method":"buffer.write"}"#)
        .await;
    until("the request runs", || core.0.lock().unwrap().is_some()).await;
    // The client cancels just as the core applies the edit: the cancel is on the wire first, then the
    // result arrives, before either task of the peer runs again.
    raw.send(r#"{"jsonrpc":"2.0","method":"$/cancel_request","params":{"id":1}}"#)
        .await;
    let applied = core.0.lock().unwrap().take().unwrap();
    applied.send(RawJson::encode(&"applied").unwrap()).unwrap();
    let answer = raw.expect().await;
    assert_eq!(answer["result"], "applied", "the edit happened: {answer}");
}

#[tokio::test]
async fn mcp_answers_no_request_its_remote_cancelled() {
    let (script, mut seen) = Script::new();
    let (_server, mut raw) = with_raw(Framing::Ndjson, config(Dialect::MCP, Limits::API), script);
    raw.send(r#"{"jsonrpc":"2.0","id":7,"method":"hang"}"#).await;
    raw.send(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":7}}"#)
        .await;
    let dropped = timeout(PATIENCE, seen.recv()).await.unwrap().unwrap();
    assert_eq!(dropped, Dropped("hang".into(), true));
    raw.send(r#"{"jsonrpc":"2.0","id":8,"method":"echo","params":[8]}"#)
        .await;
    assert_eq!(
        raw.expect().await,
        json!({"jsonrpc": "2.0", "id": 8, "result": [8]}),
        "request 7 got no answer"
    );
}

#[tokio::test]
async fn errors_and_panics_are_answered_and_the_connection_lives_on() {
    let (script, _seen) = Script::new();
    let (client, _server) = pair(
        Framing::Ndjson,
        config(Dialect::NED_API, Limits::API),
        Unhandled,
        script,
    );
    let never = CancelToken::never();
    let error = |outcome: Result<Value, PeerError>| match outcome {
        Err(PeerError::Remote(error)) => error,
        other => panic!("a remote error, not {other:?}"),
    };
    let missing = error(client.request("nope", &(), &never).await);
    assert_eq!((missing.code, missing.kind()), (-32601, ErrorKind::NotFound));
    let failed = error(client.request("fail", &(), &never).await);
    assert_eq!((failed.code, failed.data_kind()), (-32000, Some("not_found")));
    let panicked = error(client.request("panic", &(), &never).await);
    assert_eq!((panicked.code, panicked.kind()), (-32603, ErrorKind::Internal));
    assert!(panicked.message.contains("scripted panic"));
    let bad_params = error(client.request("sleep", &"soon", &never).await);
    assert_eq!(bad_params.kind(), ErrorKind::InvalidArgument);
    let fine: u8 = client.request("echo", &5, &never).await.unwrap();
    assert_eq!(fine, 5);
    let undecodable = client.request::<_, Vec<u8>>("echo", &"text", &never).await;
    assert_eq!(undecodable.unwrap_err().kind(), ErrorKind::Protocol);
}

#[tokio::test]
async fn requests_beyond_the_in_flight_limit_are_answered_busy() {
    let limits = Limits {
        max_in_flight: 2,
        ..Limits::API
    };
    let (script, _seen) = Script::new();
    let (server, mut raw) = with_raw(Framing::Ndjson, config(Dialect::NED_API, limits), script);
    for id in 1..=3 {
        raw.send(&json!({"jsonrpc": "2.0", "id": id, "method": "hang"}).to_string())
            .await;
    }
    let busy = raw.expect().await;
    assert_eq!(busy["id"], 3);
    assert_eq!(busy["error"]["data"]["kind"], "busy");
    assert_eq!(server.running(), 2);
    raw.send(r#"{"jsonrpc":"2.0","id":1,"method":"echo"}"#).await;
    let duplicate = raw.expect().await;
    assert_eq!(duplicate["id"], 1);
    assert_eq!(duplicate["error"]["code"], -32600, "id 1 is still running");
}

#[tokio::test]
async fn a_message_over_the_limit_is_answered_and_ends_the_connection() {
    for framing in BOTH {
        let limits = Limits {
            max_message: 64,
            ..Limits::API
        };
        let (peer, mut raw) = with_raw(framing, config(Dialect::NED_API, limits), Unhandled);
        let never = CancelToken::never();
        let pending = peer.request::<_, Value>("x", &(), &never);
        let remote = async {
            raw.expect().await;
            raw.send(&format!(
                r#"{{"jsonrpc":"2.0","method":"big","params":"{}"}}"#,
                "x".repeat(100)
            ))
            .await;
            let answer = raw.expect().await;
            assert_eq!(answer["id"], Value::Null);
            assert_eq!(answer["error"]["data"]["kind"], "too_large", "{framing:?}");
            assert_eq!(raw.recv().await, None, "then the peer closes its end");
        };
        let (outcome, ()) = tokio::join!(pending, remote);
        let Err(PeerError::Closed(reason)) = outcome else {
            panic!("the waiting request fails with the close");
        };
        assert_eq!(reason, CloseReason::TooLarge { limit: 64 });
        assert_eq!(peer.closed().await, CloseReason::TooLarge { limit: 64 });
        assert_eq!(peer.closed().await.kind(), ErrorKind::TooLarge);
    }
}

#[tokio::test]
async fn malformed_messages_are_answered_and_the_connection_lives_on() {
    let (script, _seen) = Script::new();
    let (_server, mut raw) = with_raw(Framing::Ndjson, config(Dialect::NED_API, Limits::API), script);
    raw.send("{not json").await;
    let answer = raw.expect().await;
    assert_eq!(
        (answer["id"].clone(), answer["error"]["code"].clone()),
        (Value::Null, json!(-32700))
    );
    raw.send(r#"[{"jsonrpc":"2.0","id":1,"method":"echo"}]"#).await;
    assert_eq!(raw.expect().await["error"]["code"], -32600, "no batches");
    raw.send(r#"{"jsonrpc":"1.0","id":4,"method":"echo"}"#).await;
    let answer = raw.expect().await;
    assert_eq!(
        (answer["id"].clone(), answer["error"]["code"].clone()),
        (json!(4), json!(-32600))
    );
    raw.send(r#"{"id":5,"method":"echo","params":{"ok":true}}"#).await;
    assert_eq!(
        raw.expect().await,
        json!({"jsonrpc": "2.0", "id": 5, "result": {"ok": true}}),
        "requests without jsonrpc are accepted, answers always carry it"
    );
}

#[tokio::test]
async fn a_result_too_large_for_the_remote_fails_its_request_alone() {
    let limits = Limits {
        max_message: 256,
        ..Limits::API
    };
    let (script, _seen) = Script::new();
    let (client, server) = pair(
        Framing::Ndjson,
        config(Dialect::NED_API, limits),
        Unhandled,
        script,
    );
    let never = CancelToken::never();
    let other = client.request::<_, u64>("sleep", &50, &never);
    // The reply envelope is smaller, so the handler grows the result to exceed the limit.
    let large = client.request::<_, Value>("grow", &300, &never);
    let (other, large) = tokio::join!(other, large);
    let Err(PeerError::Remote(error)) = large else {
        panic!("the request fails with the remote's error: {large:?}");
    };
    assert_eq!(error.kind(), ErrorKind::TooLarge, "{error}");
    assert_eq!(other.unwrap(), 50, "the connection's other request goes on");
    assert!(!client.is_closed() && !server.is_closed());
}
