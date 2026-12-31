// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ned_base::CancelToken;
use ned_rpc::framing::ndjson;
use ned_rpc::peer::Pending;
use ned_rpc::{
    CloseReason, Dialect, Frame, FrameError, FrameWrite, Incoming, Limits, Peer, PeerError, Unhandled,
};
use serde_json::{Value, json};
use support::{Dropped, Framing, PATIENCE, Raw, Script, config, until, with_raw, with_raw_pipe};
use tokio::runtime::Handle;
use tokio::sync::oneshot;
use tokio::time::{Instant, timeout};

/// Outlast `PATIENCE` so the test cannot pass by waiting for the grace period to expire.
const LONG_GRACE: Duration = Duration::from_secs(600);

#[tokio::test]
async fn the_grace_ends_by_cancelling_what_still_runs() {
    let config = config(Dialect::NED_API, Limits::API).with_eof_grace(Duration::from_millis(100));
    let (script, mut seen) = Script::new();
    let (peer, mut raw) = with_raw(Framing::Ndjson, config, script);
    raw.send(r#"{"jsonrpc":"2.0","id":"h","method":"hang"}"#).await;
    raw.shutdown().await;
    let dropped = timeout(PATIENCE, seen.recv()).await.unwrap().unwrap();
    assert_eq!(dropped, Dropped("hang".into(), true));
    assert_eq!(peer.closed().await, CloseReason::Eof);
    assert_eq!(
        raw.recv().await,
        None,
        "a request the close cancelled is not answered"
    );
    assert_eq!(peer.running(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_close_waits_at_most_5_s_for_a_remote_that_reads_nothing() {
    let limits = Limits {
        queue_messages: 4,
        ..Limits::API
    };
    // A pipe of 256 bytes that the remote never reads: the writer stalls with the queue full.
    let (peer, _raw) = with_raw_pipe(Framing::Ndjson, config(Dialect::NED_API, limits), Unhandled, 256);
    while peer
        .try_notify("event", &json!({ "pad": "z".repeat(100) }))
        .is_ok()
    {
        tokio::task::yield_now().await;
    }
    let closing = Instant::now();
    peer.close();
    assert_eq!(peer.closed().await, CloseReason::Local);
    assert!(matches!(peer.write_error(), Some(CloseReason::Io { .. })));
    let waited = closing.elapsed();
    assert!(
        waited >= Duration::from_secs(5) && waited < Duration::from_secs(6),
        "{waited:?}"
    );
}

#[tokio::test]
async fn answers_waiting_for_room_count_against_the_in_flight_limit() {
    let limits = Limits {
        max_in_flight: 2,
        queue_messages: 2,
        queue_bytes: 4096,
        ..Limits::API
    };
    let (script, _seen) = Script::new();
    // The remote never reads, so make the pipe smaller than one reply to stall the writer.
    let (peer, mut raw) = with_raw_pipe(
        Framing::Ndjson,
        config(Dialect::NED_API, limits),
        script.clone(),
        1024,
    );
    let payload = "y".repeat(2000);
    let remote = tokio::spawn(async move {
        for id in 0..30 {
            let request = json!({"jsonrpc": "2.0", "id": id, "method": "echo", "params": [payload]});
            if !raw.offer(&request.to_string()).await {
                break;
            }
        }
    });
    until("the peer gives up on the remote", || peer.is_closed()).await;
    let refused = peer.request::<_, Value>("x", &(), &CancelToken::never()).await;
    assert!(
        matches!(refused, Err(PeerError::Closed(CloseReason::Stalled))),
        "{refused:?}"
    );
    let handled = script.arrivals();
    assert!(
        handled <= 8,
        "an answer that waits for room is still in flight, so few of 30 requests ran: {handled}"
    );
    remote.abort();
}

#[tokio::test]
async fn error_answers_echoing_large_ids_are_bounded_by_bytes_too() {
    let limits = Limits {
        queue_bytes: 64 << 10,
        ..Limits::API
    };
    // A pipe of 1 KiB that the remote never reads; each refusal echoes an 8 KiB id.
    let (peer, mut raw) = with_raw_pipe(Framing::Ndjson, config(Dialect::NED_API, limits), Unhandled, 1024);
    let offered = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&offered);
    let remote = tokio::spawn(async move {
        let id = "i".repeat(8 << 10);
        for _ in 0..2000 {
            let refused = json!({"jsonrpc": "1.0", "id": id, "method": "echo"});
            if !raw.offer(&refused.to_string()).await {
                break;
            }
            count.fetch_add(1, Ordering::Relaxed);
        }
    });
    until("the peer gives up on the remote", || peer.is_closed()).await;
    let refused = peer.request::<_, Value>("x", &(), &CancelToken::never()).await;
    assert!(
        matches!(refused, Err(PeerError::Closed(CloseReason::Stalled))),
        "{refused:?}"
    );
    let offered = offered.load(Ordering::Relaxed);
    assert!(
        offered < 100,
        "about 16 answers of 8 KiB fit in 64 KiB: {offered} were taken"
    );
    remote.abort();
}

/// Stops the writer at the first frame, before any room can open in the refilled queue.
struct Paused<W> {
    writer: W,
    started: Option<oneshot::Sender<()>>,
    resume: oneshot::Receiver<()>,
}

impl<W: FrameWrite> FrameWrite for Paused<W> {
    async fn write_frame(&mut self, frame: &Frame) -> Result<(), FrameError> {
        if let Some(started) = self.started.take() {
            assert!(started.send(()).is_ok());
            assert!((&mut self.resume).await.is_ok());
        }
        self.writer.write_frame(frame).await
    }

    async fn flush(&mut self) -> Result<(), FrameError> {
        self.writer.flush().await
    }

    async fn shutdown(&mut self) -> Result<(), FrameError> {
        self.writer.shutdown().await
    }
}

/// One request held by the writer and two queued. Only the remote's input can make progress.
async fn full_queue(
    handler: impl Incoming,
) -> Result<(Peer, Raw, Vec<Pending>, oneshot::Sender<()>), PeerError> {
    let limits = Limits {
        max_message: 128,
        queue_messages: 2,
        ..Limits::API
    };
    let (a, b) = tokio::io::duplex(4096);
    let (input, output) = tokio::io::split(a);
    let (started, blocked) = oneshot::channel();
    let (release, resume) = oneshot::channel();
    let peer = Peer::start(
        &Handle::current(),
        config(Dialect::NED_API, limits).with_eof_grace(LONG_GRACE),
        ndjson::reader(input, &limits),
        Paused {
            writer: ndjson::writer(output),
            started: Some(started),
            resume,
        },
        handler,
    );
    let never = CancelToken::never();
    let mut pending = vec![peer.enqueue_request("hang", None, &never).await?];
    assert!(
        matches!(timeout(PATIENCE, blocked).await, Ok(Ok(()))),
        "the writer took the first request"
    );
    for _ in 0..limits.queue_messages {
        pending.push(peer.enqueue_request("hang", None, &never).await?);
    }
    assert!(matches!(peer.try_notify("extra", &()), Err(PeerError::QueueFull)));
    Ok((peer, Raw::new(b, Framing::Ndjson), pending, release))
}

async fn read_requests(raw: &mut Raw, count: usize) {
    for id in 1..=count {
        let request = raw.expect().await;
        assert_eq!(request["method"], "hang");
        assert_eq!(request["id"], id);
    }
}

#[tokio::test(start_paused = true)]
async fn eof_fails_a_request_waiting_for_room_but_still_allows_an_answer() {
    let (script, _seen) = Script::new();
    let (peer, mut raw, pending, release) = full_queue(script).await.unwrap();
    let never = CancelToken::never();
    let mut blocked = std::pin::pin!(peer.enqueue_request("late", None, &never));
    assert!(futures_util::poll!(&mut blocked).is_pending());
    raw.send(r#"{"id":"remote","method":"echo","params":[3]}"#).await;
    raw.shutdown().await;
    let result = timeout(PATIENCE, blocked).await;
    assert!(matches!(result, Ok(Err(PeerError::Closed(CloseReason::Eof)))));
    assert_eq!(peer.waiting(), 0);
    assert_eq!(peer.running(), 1);
    assert!(!peer.is_closed());
    release.send(()).unwrap();
    read_requests(&mut raw, pending.len()).await;
    assert_eq!(
        raw.expect().await,
        json!({"jsonrpc":"2.0","id":"remote","result":[3]})
    );
    assert_eq!(raw.recv().await, None);
    assert_eq!(peer.closed().await, CloseReason::Eof);
}
