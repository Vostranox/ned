// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The engine against `ned-test-lsp`, a real process on the real job service.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ned_base::{CancelToken, CpuPool, PoolConfig};
use ned_lsp::lsp_types::Position;
use ned_lsp::lsp_types::request::Request;
use ned_lsp::{
    ClientDelegate, DocSync, LspConfig, LspError, LspRange, LspService, PositionEncoding, ServerEvent,
    ServerHandle, ServerPhase, ServerSpec, ServerStatus, SyncBatch, Timeouts, Uri,
};
use ned_proc::{EnvPolicy, Jobs};
use ned_text::{ChangeSet, Text};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::runtime::Runtime;

const PATIENCE: Duration = Duration::from_secs(10);

enum DocumentText {}

impl Request for DocumentText {
    type Params = Value;
    type Result = Option<String>;
    const METHOD: &'static str = "ned-test/documentText";
}

enum Stats {}

impl Request for Stats {
    type Params = ();
    type Result = Value;
    const METHOD: &'static str = "ned-test/stats";
}

enum Sleep {}

impl Request for Sleep {
    type Params = Value;
    type Result = u64;
    const METHOD: &'static str = "ned-test/sleep";
}

enum Ask {}

impl Request for Ask {
    type Params = Value;
    type Result = Value;
    const METHOD: &'static str = "ned-test/ask";
}

struct Panicking;

impl ClientDelegate for Panicking {
    fn event(&self, _server: &ServerHandle, _event: ServerEvent) {
        panic!("a delegate that panics");
    }
}

struct Fixture {
    rt: Runtime,
    lsp: LspService,
    root: PathBuf,
}

fn timeouts() -> Timeouts {
    Timeouts {
        connect: PATIENCE,
        reconnect_after: Duration::from_millis(300),
        shutdown: Duration::from_secs(2),
    }
}

impl Fixture {
    fn new(name: &str) -> Self {
        Self::with(name, timeouts(), None)
    }

    fn with_reconnect(name: &str, reconnect_after: Duration) -> Self {
        let timeouts = Timeouts {
            reconnect_after,
            ..timeouts()
        };
        Self::with(name, timeouts, None)
    }

    fn with(name: &str, timeouts: Timeouts, delegate: Option<Arc<dyn ClientDelegate>>) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("a runtime");
        Self::on_runtime(name, timeouts, delegate, rt)
    }

    fn before_start(name: &str) -> Self {
        // This runtime first polls the supervisor when the test calls block_on.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a current-thread runtime");
        Self::on_runtime(name, timeouts(), None, rt)
    }

    fn on_runtime(
        name: &str,
        timeouts: Timeouts,
        delegate: Option<Arc<dyn ClientDelegate>>,
        rt: Runtime,
    ) -> Self {
        let jobs = Jobs::start(rt.handle().clone(), Arc::new(EnvPolicy::from_process())).expect("jobs");
        let mut config = LspConfig::new(rt.handle().clone(), jobs, CpuPool::new(PoolConfig::small()))
            .with_timeouts(timeouts);
        if let Some(delegate) = delegate {
            config = config.with_delegate(delegate);
        }
        let root = std::env::temp_dir().join(format!("ned-lsp-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("a root");
        Self {
            lsp: LspService::new(config),
            rt,
            root,
        }
    }

    fn start(&self, args: &[&str]) -> ServerHandle {
        self.lsp.ensure(fake(args), self.root.clone())
    }

    fn block_on<F: Future>(&self, f: F) -> F::Output {
        self.rt
            .block_on(async { tokio::time::timeout(PATIENCE, f).await.expect("in time") })
    }

    fn ready(&self, server: &ServerHandle) {
        self.block_on(server.ready(&CancelToken::never()))
            .expect("the server runs");
    }

    fn request<R: Request>(&self, server: &ServerHandle, params: R::Params) -> Result<R::Result, LspError> {
        self.block_on(server.request::<R>(params, &CancelToken::never()))
    }

    fn wait_status(&self, server: &ServerHandle, test: impl Fn(&ServerStatus) -> bool) {
        let mut status = server.subscribe();
        self.block_on(async move {
            let _ = status.wait_for(|status| test(status)).await;
        });
    }

    fn stats_when(&self, server: &ServerHandle, test: impl Fn(&Value) -> bool) -> Value {
        let mut stats = Value::Null;
        eventually(|| {
            stats = self.request::<Stats>(server, ()).expect("stats");
            test(&stats)
        });
        stats
    }

    fn uri(&self, name: &str) -> Uri {
        Uri::from_file_path(&self.root.join(name)).expect("an absolute path")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.rt.block_on(async {
            let _ = tokio::time::timeout(PATIENCE, self.lsp.stop_all()).await;
        });
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn eventually(mut done: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + PATIENCE;
    while !done() {
        assert!(std::time::Instant::now() < deadline, "not in time");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn fake(args: &[&str]) -> Arc<ServerSpec> {
    Arc::new(ServerSpec::new(env!("CARGO_BIN_EXE_ned-test-lsp")).with_args(args.iter().copied()))
}

fn string(text: &Text) -> String {
    text.slice(0..text.len()).to_string()
}

fn served(fixture: &Fixture, server: &ServerHandle, uri: &Uri) -> Option<String> {
    fixture
        .request::<DocumentText>(server, json!({"uri": uri}))
        .expect("the fake answers")
}

fn asked(fixture: &Fixture, server: &ServerHandle, method: &str, params: Value) -> Value {
    fixture
        .request::<Ask>(server, json!({"method": method, "params": params}))
        .expect("the fake answers")
}

fn edit(
    sync: &mut DocSync,
    text: &mut Text,
    edits: &[(std::ops::Range<usize>, &str)],
    enc: PositionEncoding,
) {
    let mut builder = ChangeSet::builder(text.len());
    for (at, insert) in edits {
        builder.replace(at.clone(), insert);
    }
    let changes = builder.build();
    let before = text.clone();
    changes.apply(text);
    sync.record(&before, &changes, enc);
}

#[test]
fn file_watches_are_neither_advertised_nor_registered() {
    let fixture = Fixture::new("watches");
    let server = fixture.start(&["--quiet"]);
    fixture.ready(&server);
    let caps = ned_lsp::requests::client_capabilities(server.spec());
    let watches = caps.workspace.unwrap().did_change_watched_files.unwrap();
    assert_eq!(watches.dynamic_registration, Some(false));
    let params = json!({"registrations": [{
        "id": "watch",
        "method": "workspace/didChangeWatchedFiles",
        "registerOptions": {"watchers": [{"globPattern": "**/*.rs"}]}
    }]});
    let reply = asked(&fixture, &server, "client/registerCapability", params);
    assert_eq!(reply["error"]["code"], -32602);
    assert!(server.registrations().is_empty());
}

#[test]
fn the_default_delegate_declines_server_requests() {
    let fixture = Fixture::new("asks");
    let server = fixture.start(&["--quiet"]);
    fixture.ready(&server);
    let edit = json!({"edit": {"changes": {}}});
    let applied = asked(&fixture, &server, "workspace/applyEdit", edit);
    assert_eq!(
        applied["result"]["applied"], false,
        "the default delegate applies nothing"
    );
    let shown = asked(
        &fixture,
        &server,
        "window/showDocument",
        json!({"uri": fixture.uri("a.rs")}),
    );
    assert_eq!(shown["result"], json!({"success": false}));
    let picked = asked(
        &fixture,
        &server,
        "window/showMessageRequest",
        json!({"type": 3, "message": "pick", "actions": [{"title": "yes"}]}),
    );
    assert_eq!(picked["result"], Value::Null, "no action picked");
    let unknown = asked(&fixture, &server, "ned-test/unknownRequest", Value::Null);
    assert_eq!(unknown["error"]["code"], -32601, "method not found: {unknown}");
}

/// Different servers can have the same generation.
#[test]
fn a_bound_request_never_reaches_a_different_connection() {
    let fixture = Fixture::new("bound");
    let first = fixture.start(&["--quiet"]);
    let other = fixture.start(&["--quiet", "--log-requests"]);
    fixture.ready(&first);
    fixture.ready(&other);
    let uri = fixture.uri("main.rs");
    let connection = first.did_open(uri.clone(), "rust", 1, Text::from("first"));
    other.did_open(uri.clone(), "rust", 1, Text::from("other"));
    let read = |server: &ServerHandle| {
        fixture.block_on(server.request_on::<DocumentText>(
            connection,
            json!({"uri": uri}),
            &CancelToken::never(),
        ))
    };
    assert_eq!(read(&first).unwrap().as_deref(), Some("first"));
    assert!(matches!(read(&other), Err(LspError::Cancelled)));
    first.restart();
    fixture.wait_status(&first, |s| {
        s.phase == ServerPhase::Running && s.generation > connection.1
    });
    first.did_open(uri.clone(), "rust", 2, Text::from("again"));
    assert!(matches!(read(&first), Err(LspError::Cancelled)));
}

/// Pauses the drain in the encoder, before the peer takes the following changes.
#[derive(serde::Deserialize)]
struct Gate {
    #[serde(skip)]
    resume: Option<Mutex<std::sync::mpsc::Receiver<()>>>,
}

impl serde::Serialize for Gate {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let Some(resume) = &self.resume {
            let _ = resume.lock().recv_timeout(PATIENCE);
        }
        serializer.serialize_unit()
    }
}

impl ned_lsp::lsp_types::notification::Notification for Gate {
    type Params = Gate;
    const METHOD: &'static str = "$/gate";
}

fn pause_drain(server: &ServerHandle) -> std::sync::mpsc::Sender<()> {
    let (release, resume) = std::sync::mpsc::channel();
    server.notify::<Gate>(Gate {
        resume: Some(Mutex::new(resume)),
    });
    release
}

#[test]
fn backlog_keeps_a_request_between_the_changes_it_separates() {
    let fixture = Fixture::new("backlog-order");
    let server = fixture.start(&["--quiet", "--sync", "full"]);
    fixture.ready(&server);
    let uri = fixture.uri("order.rs");
    server.did_open(uri.clone(), "rust", 1, Text::from("one"));
    let release = pause_drain(&server);
    server.did_change(&uri, 2, SyncBatch::Full(Text::from("two")));
    fixture.block_on(async {
        let token = CancelToken::never();
        let mut read = Box::pin(server.request::<DocumentText>(json!({"uri": uri}), &token));
        assert!(futures_util::poll!(&mut read).is_pending());
        server.did_change(&uri, 3, SyncBatch::Full(Text::from("three")));
        let mut cancelled = Box::pin(server.request_raw("ned-test/stats", None, &token));
        assert!(futures_util::poll!(&mut cancelled).is_pending());
        drop(cancelled);
        server.did_save(&uri, None);
        release.send(()).expect("drain");
        // Leave the caller unscheduled until the drain has passed version 3.
        eventually(|| {
            server
                .log_since(0)
                .iter()
                .any(|e| e.text.contains("textDocument/didSave"))
        });
        assert_eq!(read.await.expect("read").as_deref(), Some("two"));
    });
    assert_eq!(served(&fixture, &server, &uri).as_deref(), Some("three"));
}

#[test]
fn documents_sync_incrementally_in_every_encoding() {
    let fixture = Fixture::new("encodings");
    let modes = [
        ("negotiate", PositionEncoding::Utf8),
        ("utf-16", PositionEncoding::Utf16),
        ("utf-32", PositionEncoding::Utf32),
    ];
    for (mode, expected) in modes {
        let server = fixture.start(&["--quiet", "--encoding", mode]);
        fixture.ready(&server);
        let encoding = server.encoding().expect("a running connection");
        assert_eq!(encoding, expected, "--encoding {mode}");
        let uri = fixture.uri(&format!("{mode}.rs"));
        let mut text = Text::from(
            format!(
                "fn é() {{\r\n\t😀 = \"中\";\r\n}}\n{}",
                "// padding line\n".repeat(60)
            )
            .as_str(),
        );
        server.did_open(uri.clone(), "rust", 1, text.clone());
        let mut sync = server.doc_sync();
        edit(&mut sync, &mut text, &[(3..5, "ü"), (12..16, "🦀🦀")], encoding);
        edit(&mut sync, &mut text, &[(0..0, "// x\n")], encoding);
        server.did_change(&uri, 2, sync.take(&text).expect("a batch"));
        edit(&mut sync, &mut text, &[(29..32, ""), (40..40, "\r\n")], encoding);
        server.did_change(&uri, 3, sync.take(&text).expect("a batch"));
        assert_eq!(
            served(&fixture, &server, &uri),
            Some(string(&text)),
            "--encoding {mode}"
        );
        let stats = fixture.request::<Stats>(&server, ()).expect("stats");
        assert_eq!(stats["full_changes"], 0, "{stats}");
        assert!(stats["incremental_changes"].as_u64() >= Some(3), "{stats}");
        server.did_close(&uri);
        assert!(!server.is_open(&uri));
    }
}

#[test]
fn preinitialization_ranges_do_not_assume_the_negotiated_encoding() {
    let fixture = Fixture::before_start("early-encoding");
    let server = fixture.start(&["--quiet", "--encoding", "utf-16"]);
    let uri = fixture.uri("emoji.rs");
    assert!(
        matches!(
            server.status().phase,
            ServerPhase::Starting | ServerPhase::Initializing
        ),
        "ensure returns before the server runs"
    );
    let mut text = Text::from("😀abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqrstuvwxyz");
    server.did_open(uri.clone(), "rust", 1, text.clone());
    let mut sync = server.doc_sync();
    edit(&mut sync, &mut text, &[(4..5, "A")], PositionEncoding::Utf8);
    let batch = sync.take(&text).unwrap();
    assert!(!batch.is_full());
    server.did_change(&uri, 2, batch);
    assert_eq!(served(&fixture, &server, &uri), Some(string(&text)));
    assert_eq!(
        fixture.request::<Stats>(&server, ()).unwrap()["incremental_changes"],
        1
    );
}

const SAVE_TEXT: &str = r#"textDocumentSync={"openClose":true,"change":2,"save":{"includeText":true}}"#;

#[test]
fn a_save_during_startup_waits_for_the_servers_text_preference() {
    for (name, args, expected) in [
        (
            "save-text",
            &["--quiet", "--capability", SAVE_TEXT][..],
            json!("saved"),
        ),
        ("save-no-text", &["--quiet"][..], Value::Null),
    ] {
        let fixture = Fixture::before_start(name);
        let server = fixture.start(args);
        let uri = fixture.uri("saved.rs");
        server.did_open(uri.clone(), "rust", 1, Text::from("initial"));
        server.did_save(&uri, Some(Text::from("saved")));
        let stats = fixture.stats_when(&server, |stats| stats["saved"] == 1);
        assert_eq!(stats["saved_text"], expected);
    }
}

#[test]
fn a_cancelled_request_ends_at_once_and_the_server_hears_of_it() {
    let fixture = Fixture::new("cancel");
    let server = fixture.start(&["--quiet"]);
    fixture.ready(&server);
    let tok = CancelToken::detached();
    let waiting = {
        let (server, tok) = (server.clone(), tok.clone());
        fixture
            .rt
            .spawn(async move { server.request::<Sleep>(json!({"ms": 10_000}), &tok).await })
    };
    fixture.stats_when(&server, |stats| stats["sleeps"] == 1);
    tok.cancel();
    let result = fixture.block_on(waiting).unwrap();
    assert_eq!(result, Err(LspError::Cancelled));
    assert_eq!(fixture.request::<Sleep>(&server, json!({"ms": 1})), Ok(1));
    fixture.stats_when(&server, |stats| stats["cancelled"] == 1);
}

#[test]
fn a_server_that_breaks_the_protocol_soon_after_starting_fails() {
    // The process stays alive after the protocol error. Counting cleanup time would push
    // its lifetime past the reconnect delay.
    let fixture = Fixture::with_reconnect("garbage", Duration::from_millis(1500));
    let server = fixture.start(&["--quiet", "--garbage-after", "300"]);
    let status = fixture.block_on(server.stopped());
    assert_eq!(status.phase, ServerPhase::Failed, "{status:?}");
    assert_eq!(status.restarts, 0);
}

#[test]
fn only_manual_restart_renews_the_crash_budget() {
    let fixture = Fixture::with_reconnect("backoff", Duration::ZERO);
    let args = ["--quiet", "--crash-after-initialize"];
    let server = fixture.start(&args);
    let failed = fixture.block_on(server.stopped());
    assert_eq!((failed.phase, failed.generation), (ServerPhase::Failed, 4));
    assert_eq!(fixture.start(&args).status().phase, ServerPhase::Failed);
    server.restart();
    assert_eq!(fixture.block_on(server.stopped()).generation, 8);
}

#[test]
fn ensure_never_runs_a_second_server_beside_one_that_stops_or_restarts() {
    let fixture = Fixture::new("one");
    let args = ["--quiet", "--stall", "shutdown=500"];
    let server = fixture.start(&args);
    fixture.ready(&server);
    server.restart();
    assert_eq!(fixture.start(&args).id(), server.id(), "during a restart");
    fixture.wait_status(&server, |status| {
        status.phase == ServerPhase::Running && status.generation == 2
    });
    fixture.lsp.shutdown_all();
    let revived = fixture.start(&args);
    assert_eq!(revived.id(), server.id(), "while it shuts down");
    fixture.wait_status(&server, |status| {
        status.phase == ServerPhase::Running && status.generation == 3
    });
    assert_eq!(fixture.lsp.servers().len(), 1);
    fixture.block_on(fixture.lsp.stop_all());
    assert_eq!(server.status().phase, ServerPhase::Stopped);
    let restarted = fixture.start(&args);
    assert_eq!(restarted.id(), server.id(), "a stopped server starts again");
    fixture.ready(&server);
    assert_eq!(server.status().generation, 4);
}

#[test]
fn shutdown_interrupts_a_hung_restart_and_ends_the_supervisor() {
    let fixture = Fixture::new("hang-restart");
    let server = fixture.start(&["--quiet", "--hang"]);
    fixture.ready(&server);
    server.restart();
    fixture.wait_status(&server, |s| s.phase == ServerPhase::Restarting);
    server.shutdown();
    let status = fixture.block_on(server.stopped());
    assert_eq!(status.phase, ServerPhase::Stopped);
    assert_eq!(status.generation, 1, "no replacement after shutdown");
}

#[test]
fn a_panicking_delegate_does_not_take_the_server_down() {
    let fixture = Fixture::with("panicky", timeouts(), Some(Arc::new(Panicking)));
    let server = fixture.start(&["--quiet"]);
    fixture.ready(&server);
    assert_eq!(fixture.request::<Sleep>(&server, json!({"ms": 1})), Ok(1));
}

#[test]
fn a_bad_batch_fails_its_message_not_the_server() {
    let fixture = Fixture::new("bad-batch");
    let server = fixture.start(&["--quiet"]);
    fixture.ready(&server);
    let uri = fixture.uri("bad.rs");
    let text = Text::from("aé");
    server.did_open(uri.clone(), "rust", 1, text.clone());
    let splits_a_character = SyncBatch::Incremental {
        base: text.clone(),
        ranges: vec![(LspRange::new(Position::new(0, 1), Position::new(0, 1)), 1..2)],
        now: text,
    };
    server.did_change(&uri, 2, splits_a_character);
    assert_eq!(served(&fixture, &server, &uri).as_deref(), Some("aé"));
    assert!(
        server
            .log_since(0)
            .iter()
            .any(|e| e.text.starts_with("cannot write textDocument/didChange"))
    );
}
