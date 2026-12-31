// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The Claude IDE server against `fake-claude-ide`, a WebSocket client that speaks
//! as Claude Code 2.1.296 did in the captured runs (`tests/data/oracles/ide/runs/r*/ide.jsonl`).

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "this thread waits for the services runtime, never on the core"
)]

mod claude {
    pub mod fake_ide {
        use std::sync::mpsc as std_mpsc;
        use std::time::Duration;

        use futures_util::{SinkExt as _, StreamExt as _};
        use serde_json::Value as Json;
        use tokio::net::TcpStream;
        use tokio::runtime::Runtime;
        use tokio::sync::mpsc;
        use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
        use tokio_tungstenite::tungstenite::http::HeaderValue;
        use tokio_tungstenite::tungstenite::{Error as WsError, Message};

        #[derive(Clone, Debug, Default)]
        pub struct Upgrade {
            pub token: Option<String>,
            pub origin: Option<String>,
            pub host: Option<String>,
        }

        pub struct FakeIde {
            out: mpsc::UnboundedSender<Option<String>>,
            incoming: std_mpsc::Receiver<Result<Json, String>>,
            pub protocol: Option<String>,
        }

        /// A refused upgrade returns its HTTP status.
        pub fn connect(rt: &Runtime, port: u16, upgrade: &Upgrade) -> Result<FakeIde, u16> {
            let mut request = format!("ws://127.0.0.1:{port}/")
                .into_client_request()
                .expect("a request");
            let headers = request.headers_mut();
            headers.insert("sec-websocket-protocol", HeaderValue::from_static("mcp"));
            headers.insert(
                "user-agent",
                HeaderValue::from_static("claude-code/2.1.296 (cli)"),
            );
            if let Some(token) = &upgrade.token {
                headers.insert(
                    "x-claude-code-ide-authorization",
                    HeaderValue::from_str(token).expect("a token"),
                );
            }
            if let Some(origin) = &upgrade.origin {
                headers.insert("origin", HeaderValue::from_str(origin).expect("an origin"));
            }
            if let Some(host) = &upgrade.host {
                headers.insert("host", HeaderValue::from_str(host).expect("a host"));
            }
            let (socket, response) = rt
                .block_on(async move {
                    let stream = TcpStream::connect(("127.0.0.1", port))
                        .await
                        .expect("the server listens");
                    tokio_tungstenite::client_async(request, stream).await
                })
                .map_err(|err| match err {
                    WsError::Http(response) => response.status().as_u16(),
                    other => panic!("the upgrade failed otherwise: {other}"),
                })?;
            let protocol = response
                .headers()
                .get("sec-websocket-protocol")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let (mut sink, mut stream) = socket.split();
            let (out, mut queued) = mpsc::unbounded_channel::<Option<String>>();
            rt.spawn(async move {
                while let Some(next) = queued.recv().await {
                    let Some(text) = next else {
                        let _ = sink.close().await;
                        return;
                    };
                    if sink.send(Message::text(text)).await.is_err() {
                        return;
                    }
                }
            });
            let (tx, incoming) = std_mpsc::channel();
            rt.spawn(async move {
                while let Some(message) = stream.next().await {
                    let decoded = match message {
                        Ok(Message::Text(text)) => serde_json::from_str(&text).map_err(|e| e.to_string()),
                        Ok(Message::Close(_)) => return,
                        Ok(_) => continue,
                        Err(e) => Err(e.to_string()),
                    };
                    if tx.send(decoded).is_err() {
                        return;
                    }
                }
            });
            Ok(FakeIde {
                out,
                incoming,
                protocol,
            })
        }

        impl FakeIde {
            pub fn send(&self, message: &Json) {
                self.out.send(Some(message.to_string())).expect("the writer runs");
            }

            pub fn next(&self, wait: Duration) -> Option<Json> {
                match self.incoming.recv_timeout(wait) {
                    Ok(Ok(json)) => Some(json),
                    Ok(Err(err)) => panic!("IDE response failed: {err}"),
                    Err(std_mpsc::RecvTimeoutError::Timeout) => None,
                    Err(std_mpsc::RecvTimeoutError::Disconnected) => {
                        panic!("IDE disconnected while awaiting a response")
                    }
                }
            }

            pub fn close(&self) {
                let _ = self.out.send(None);
            }
        }
    }

    pub mod editor {
        use std::path::{Path, PathBuf};
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        use ned_agents::claude::ide_server::{self, IdeOptions, IdeServer, Status};
        pub use ned_app::headless::Harness;
        use ned_app::headless::{HarnessOpts, ext};
        use ned_base::{BufferId, CancelToken};
        use ned_core::command::dispatch::{ResolvedCall, run_outermost};
        use ned_core::command::invocation::InvokeOrigin;
        use ned_display::KeySeq;
        use serde_json::{Value as Json, json};

        use super::fake_ide::{self, FakeIde, Upgrade};

        pub const LIMIT: Duration = Duration::from_secs(20);

        /// The file the captured runs edit, as it was before.
        pub const HELLO: &str = "x = 1\nfn probe_selected() {}\nlet y = 2;\nprint(x)\n";

        pub fn harness() -> Harness {
            Harness::new(HarnessOpts {
                services: ext::services("integration"),
                files: vec![("hello.py".to_owned(), HELLO.to_owned())],
                ..HarnessOpts::default()
            })
            .expect("a harness")
        }

        pub fn lock_dir(h: &Harness) -> PathBuf {
            h.isolation().root().join("claude").join("ide")
        }

        pub fn start(h: &mut Harness) -> (IdeServer, u16) {
            let options = IdeOptions {
                lock_dir: Some(lock_dir(h)),
                export: true,
            };
            let server = h
                .update(|cx| ide_server::start(cx, options))
                .expect("the server starts");
            let port = until(h, "the server listens", |_| match server.status() {
                Status::Listening(port) => Some(port),
                Status::Down(why) => panic!("the server is down: {why}"),
                Status::Starting => None,
            });
            (server, port)
        }

        pub fn until<T>(h: &mut Harness, what: &str, mut f: impl FnMut(&mut Harness) -> Option<T>) -> T {
            let started = Instant::now();
            loop {
                h.settle();
                if let Some(value) = f(h) {
                    return value;
                }
                assert!(started.elapsed() < LIMIT, "never: {what}");
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        pub fn claude(h: &Harness, server: &IdeServer, port: u16) -> FakeIde {
            let upgrade = Upgrade {
                token: Some(server.token().to_owned()),
                ..Upgrade::default()
            };
            fake_ide::connect(h.services_runtime(), port, &upgrade).expect("the upgrade succeeds")
        }

        /// Returns the reply and all messages received before it.
        pub fn answer(h: &mut Harness, claude: &FakeIde, id: u64) -> (Json, Vec<Json>) {
            let mut others = Vec::new();
            let found = until(h, &format!("the answer to {id}"), |_| {
                let message = claude.next(Duration::from_millis(2))?;
                if message["id"] == json!(id) {
                    return Some(message);
                }
                others.push(message);
                None
            });
            (found, others)
        }

        /// This drops earlier messages. Use `answer` to check for unexpected notifications.
        pub fn call(h: &mut Harness, claude: &FakeIde, id: u64, method: &str, params: &Json) -> Json {
            claude.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
            answer(h, claude, id).0
        }

        pub fn handshake(h: &mut Harness, claude: &FakeIde, pid: u32) -> Json {
            let init = call(
                h,
                claude,
                0,
                "initialize",
                &json!({ "protocolVersion": "2025-11-25", "capabilities": { "roots": { "listChanged": true } },
                         "clientInfo": { "name": "claude-code", "version": "2.1.296" } }),
            );
            claude.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
            claude.send(&json!({ "jsonrpc": "2.0", "method": "ide_connected", "params": { "pid": pid } }));
            init
        }

        pub fn review(h: &mut Harness) -> Option<BufferId> {
            h.update(|cx| {
                let ed = cx.editor();
                ed.buffers
                    .iter()
                    .find(|(_, b)| b.name().starts_with("proposal:"))
                    .map(|(id, _)| id)
            })
        }

        pub fn show(h: &mut Harness, b: BufferId) {
            h.update(|cx| {
                let ed = cx.editor();
                let view = ed.views.iter().find(|(_, v)| v.buffer == b).map(|(id, _)| id);
                match view {
                    Some(view) => ned_core::view::ops::select(ed, view).expect("selected"),
                    None => {
                        let frame = ed.focused_frame().expect("a frame");
                        let view = ed.focused_view(frame).expect("a window");
                        ned_core::view::ops::show(ed, view, b).expect("shown");
                    }
                }
            });
        }

        pub fn command(h: &mut Harness, name: &str) {
            let name = name.to_owned();
            let (tx, rx) = std::sync::mpsc::channel();
            h.run("command", move |core| async move {
                let call = core
                    .read(|r| {
                        let ed = r.editor();
                        let frame = ed.focused_frame()?;
                        Some(ResolvedCall {
                            command: ed.reg.commands.id(&name)?,
                            keys: KeySeq::Keys(std::iter::empty().collect()),
                            origin: InvokeOrigin::Lua,
                            input: Default::default(),
                            args: None,
                            prefix: None,
                            shift_translated: false,
                            frame,
                            view: ed.focused_view(frame)?,
                            press: None,
                        })
                    })
                    .expect("outside update")
                    .expect("the command and a window");
                tx.send(run_outermost(&core, call).await).expect("command waiter");
            });
            until(h, "command completion", |_| rx.try_recv().ok()).expect("the command succeeds");
        }

        pub fn decide(h: &mut Harness, keep: bool) {
            let b = until(h, "the review shows", review);
            show(h, b);
            if keep {
                command(h, "review.keep_all");
                command(h, "review.finish");
            } else {
                command(h, "review.abort");
            }
        }

        pub fn visit(h: &mut Harness, path: &Path) -> BufferId {
            let path = path.to_path_buf();
            h.run("visit", move |core| async move {
                let view = core
                    .read(|r| {
                        let ed = r.editor();
                        ed.focused_frame().and_then(|f| ed.focused_view(f))
                    })
                    .expect("outside update")
                    .expect("a window");
                ned_core::files::visit::find(&core, view, &path, &CancelToken::detached()).await
            })
            .expect("visited")
            .expect("the file loads")
        }

        pub fn on_disk(path: &Path) -> String {
            std::fs::read_to_string(path).expect("the file")
        }

        pub fn name(s: &str) -> Arc<str> {
            Arc::from(s)
        }
    }

    mod ide_server {
        use std::path::Path;
        use std::process::{Child, Command};
        use std::time::Duration;

        use ned_agents::claude::ide_server::{self, PORT_VAR};
        use ned_core::diagnostics::store::{DiagSource, Diagnostic, Severity};
        use ned_core::event::EventKind;
        use ned_proc::ChildContext;
        use ned_text::Selection;
        use serde_json::{Value as Json, json};

        use super::editor::*;
        use super::fake_ide::{self, Upgrade};

        struct StandIn(Child);

        impl Drop for StandIn {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        fn stand_in(dir: &Path) -> StandIn {
            StandIn(
                Command::new(ned_platform::test_tools::posix_tool("sleep"))
                    .arg("60")
                    .current_dir(dir)
                    .spawn()
                    .expect("sleep runs"),
            )
        }

        #[test]
        fn shutdown_while_starting_never_publishes_a_port_or_a_lock() {
            let mut h = harness();
            let options = ide_server::IdeOptions {
                lock_dir: Some(lock_dir(&h)),
                export: true,
            };
            let server = h.update(|cx| ide_server::start(cx, options)).expect("server");
            h.services_runtime().block_on(server.stop());
            assert!(matches!(server.status(), ide_server::Status::Down(_)));
            assert!(server.lockfile().is_none());
            assert!(
                !h.update(|cx| cx.services().env.build(ChildContext::Term, &[]))
                    .iter()
                    .any(|(name, _)| name == PORT_VAR)
            );
        }

        #[test]
        fn stopping_interrupts_an_incomplete_websocket_handshake() {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut h = harness();
            let (server, port) = start(&mut h);
            let mut stream = h.services_runtime().block_on(async {
                let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
                    .await
                    .expect("client");
                stream
                    .write_all(b"GET / HTTP/1.1\r\n")
                    .await
                    .expect("partial handshake");
                stream
            });
            let connected = claude(&h, &server, port);
            handshake(&mut h, &connected, u32::MAX);
            let closed = h.services_runtime().block_on(async {
                server.stop().await;
                tokio::time::timeout(Duration::from_secs(2), stream.read(&mut [0]))
                    .await
                    .expect("the server closed the unfinished upgrade")
            });
            match closed {
                Ok(0) => (),
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => (),
                other => panic!("unfinished upgrade stayed open: {other:?}"),
            }
        }

        #[test]
        fn the_lockfile_is_private_and_the_port_reaches_terminals_until_the_server_stops() {
            let mut h = harness();
            let (server, port) = start(&mut h);
            let lock = until(&mut h, "the lockfile", |_| {
                server.lockfile().filter(|p| p.exists())
            });
            assert_eq!(lock, lock_dir(&h).join(format!("{port}.lock")));
            if ned_platform::RUNNING_ON_WINDOWS {
                // No mode bits: the token stays private only when no DACL entry lets anyone else in.
                assert_eq!(
                    ned_platform::test_tools::private_to_owner(&lock).expect("its DACL"),
                    Some(true),
                    "the lockfile is its owner's only"
                );
            } else {
                let mode = ned_platform::test_tools::mode(&lock)
                    .expect("stat")
                    .map(|m| m & 0o777);
                assert_eq!(mode, Some(0o600));
            }
            let content: Json = serde_json::from_str(&on_disk(&lock)).expect("json");
            assert_eq!(content["authToken"], server.token());
            assert_eq!(content["transport"], "ws");
            assert_eq!(content["ideName"], "ned");
            assert_eq!(content["pid"], std::process::id());
            let exported = |h: &mut Harness, context| {
                h.update(|cx| cx.services().env.build(context, &[]))
                    .into_iter()
                    .find(|(name, _)| name == PORT_VAR)
                    .map(|(_, value)| value)
            };
            assert_eq!(
                exported(&mut h, ChildContext::Term),
                Some(port.to_string().into())
            );
            assert_eq!(
                exported(&mut h, ChildContext::Compile),
                None,
                "only terminals and agents"
            );
            let stopped = h.update(|cx| ide_server::server(cx.editor()).expect("running").stop());
            until(&mut h, "the lockfile goes with the server", |_| {
                (!lock.exists()).then_some(())
            });
            drop(stopped);
            assert_eq!(exported(&mut h, ChildContext::Term), None);
        }

        #[test]
        fn upgrades_without_the_token_from_a_browser_or_to_a_foreign_host_are_refused() {
            let mut h = harness();
            let (server, port) = start(&mut h);
            let token = Some(server.token().to_owned());
            let refused = |upgrade: Upgrade| fake_ide::connect(h.services_runtime(), port, &upgrade).err();
            assert_eq!(refused(Upgrade::default()), Some(403), "no token");
            let wrong = Upgrade {
                token: Some("0".repeat(32)),
                ..Upgrade::default()
            };
            assert_eq!(refused(wrong), Some(403), "a wrong token");
            let browser = Upgrade {
                token: token.clone(),
                origin: Some("https://example.com".to_owned()),
                ..Upgrade::default()
            };
            assert_eq!(refused(browser), Some(403), "an Origin");
            let rebound = Upgrade {
                token: token.clone(),
                host: Some(format!("attacker.example:{port}")),
                ..Upgrade::default()
            };
            assert_eq!(refused(rebound), Some(403), "a foreign Host");
            let local = Upgrade {
                token,
                host: Some(format!("localhost:{port}")),
                ..Upgrade::default()
            };
            let claude =
                fake_ide::connect(h.services_runtime(), port, &local).expect("localhost is the server");
            assert_eq!(
                claude.protocol.as_deref(),
                Some("mcp"),
                "the subprotocol is echoed"
            );
        }

        #[test]
        fn claude_finds_exactly_the_four_tools_and_nothing_it_should_not() {
            let mut h = harness();
            let (server, port) = start(&mut h);
            let claude = claude(&h, &server, port);
            let init = handshake(&mut h, &claude, u32::MAX);
            assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
            assert_eq!(init["result"]["serverInfo"]["name"], "ned");
            let tools = call(&mut h, &claude, 1, "tools/list", &json!({}));
            let names: Vec<&str> = tools["result"]["tools"]
                .as_array()
                .expect("tools")
                .iter()
                .map(|t| t["name"].as_str().expect("a name"))
                .collect();
            assert_eq!(
                names,
                ["openDiff", "close_tab", "closeAllDiffTabs", "getDiagnostics"]
            );
            let execute = call(
                &mut h,
                &claude,
                2,
                "tools/call",
                &json!({ "name": "executeCode", "arguments": { "code": "1" } }),
            );
            assert!(execute.get("error").is_some(), "{execute}");
            assert_eq!(call(&mut h, &claude, 3, "ping", &json!({}))["result"], json!({}));
            assert_eq!(
                call(&mut h, &claude, 4, "resources/list", &json!({}))["result"],
                json!({ "resources": [] })
            );
            assert_eq!(
                call(&mut h, &claude, 5, "logging/setLevel", &json!({}))["error"]["code"],
                -32601
            );
            let none = call(
                &mut h,
                &claude,
                6,
                "tools/call",
                &json!({ "name": "closeAllDiffTabs", "arguments": {} }),
            );
            assert_eq!(none["result"]["content"][0]["text"], "CLOSED_0_DIFF_TABS");
            until(&mut h, "one connection", |_| {
                (server.connections() == 1).then_some(())
            });
        }

        fn open_diff(claude: &fake_ide::FakeIde, id: u64, path: &Path, new: &str) {
            let file = path.display().to_string();
            claude.send(
                &json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {
                "name": "openDiff",
                "arguments": { "old_file_path": file, "new_file_path": file, "new_file_contents": new,
                               "tab_name": "✻ [Claude Code] hello.py (a55cd1) ⧉" } } }),
            );
        }

        #[test]
        fn a_kept_diff_returns_the_edited_text_without_writing_the_file() {
            let mut h = harness();
            let (server, port) = start(&mut h);
            let claude = claude(&h, &server, port);
            handshake(&mut h, &claude, u32::MAX);
            let path = h.path("hello.py");
            open_diff(&claude, 7, &path, &HELLO.replace("x = 1", "x = 42"));
            let b = until(&mut h, "review", review);
            show(&mut h, b);
            h.keys("M-x list.edit_toggle RET").settle();
            h.update(|cx| {
                let ed = cx.editor();
                let field = ned_core::list::editable::field_ranges(ed, b)[0].clone();
                let text = ed.buffers.get(b).expect("review buffer").text();
                assert_eq!(text.slice(field.clone()).to_cow(), "x = 42");
                let view = ed
                    .focused_frame()
                    .and_then(|f| ed.focused_view(f))
                    .expect("review window");
                ed.views.get_mut(view).expect("visible").sels = ned_text::SelectionSet::new(field.end);
            });
            command(&mut h, "modal.insert");
            h.type_text("0");
            command(&mut h, "list.edit_commit");
            command(&mut h, "review.finish");
            let (saved, _) = answer(&mut h, &claude, 7);
            let content = &saved["result"]["content"];
            assert_eq!(content[0]["text"], "FILE_SAVED");
            assert_eq!(content[1]["text"], HELLO.replace("x = 1", "x = 420"));
            assert_eq!(on_disk(&path), HELLO);
        }

        #[test]
        fn a_tab_claude_closes_or_a_connection_that_ends_withdraws_its_review() {
            let mut h = harness();
            let (server, port) = start(&mut h);
            let claude = claude(&h, &server, port);
            handshake(&mut h, &claude, u32::MAX);
            let path = h.path("hello.py");
            open_diff(&claude, 7, &path, "changed\n");
            until(&mut h, "the review shows", review);
            claude.send(&json!({"jsonrpc":"2.0","id":8,"method":"tools/call",
                "params":{ "name": "close_tab", "arguments": { "tab_name": "✻ [Claude Code] hello.py (a55cd1) ⧉" } }}));
            let (closed, earlier) = answer(&mut h, &claude, 8);
            assert_eq!(closed["result"]["content"][0]["text"], "TAB_CLOSED");
            let diff = earlier
                .into_iter()
                .find(|reply| reply["id"] == 7)
                .unwrap_or_else(|| answer(&mut h, &claude, 7).0);
            assert_eq!(
                diff["result"]["content"][0]["text"], "DIFF_REJECTED",
                "never TAB_CLOSED: {diff}"
            );
            until(&mut h, "the review goes", |h| review(h).is_none().then_some(()));

            open_diff(&claude, 9, &path, "changed again\n");
            until(&mut h, "the second review shows", review);
            claude.close();
            until(&mut h, "the connection's review goes", |h| {
                review(h).is_none().then_some(())
            });
            until(&mut h, "no connection", |_| {
                (server.connections() == 0).then_some(())
            });
            assert_eq!(on_disk(&path), HELLO);
        }

        #[test]
        fn a_private_file_opened_through_a_link_shares_no_selection_and_no_diagnostics() {
            let mut h = harness();
            let (server, port) = start(&mut h);
            h.fixture()
                .write(".env", "TOKEN=private\n")
                .expect("a private file");
            let link = h.path("settings");
            if !ned_platform::test_tools::symlink_or_skip(h.path(".env"), &link) {
                return;
            }
            let process = stand_in(h.fixture().dir());
            let claude = claude(&h, &server, port);
            handshake(&mut h, &claude, process.0.id());
            let hello = h.path("hello.py");
            visit(&mut h, &hello);
            until(&mut h, "Claude follows the selection", |h| {
                h.advance(ide_server::SELECTION_DEBOUNCE);
                claude
                    .next(Duration::from_millis(2))
                    .filter(|m| m["method"] == "selection_changed")
            });
            let b = visit(&mut h, &link);
            h.update(|cx| {
                let ed = cx.editor();
                ed.diagnostics.replace(
                    b,
                    DiagSource::Checker(name("dotenv")),
                    None,
                    vec![Diagnostic {
                        range: 0..5,
                        severity: Severity::Warning,
                        message: name("TOKEN=private is no name"),
                        source: name("dotenv"),
                        code: None,
                        tags: Default::default(),
                        item: None,
                    }],
                );
                let view = ed.view_showing(b).expect("shown");
                let sels = &mut ed.views.get_mut(view).expect("the window").sels;
                sels.set(
                    0,
                    Selection {
                        mark: Some(0),
                        ..Selection::at(13)
                    },
                );
                sels.set_region(ned_text::RegionState::Active);
                cx.emit(EventKind::CommandPost, None, Vec::new());
            });
            // Give a leaked selection time to arrive before checking messages queued ahead of the replies.
            for _ in 0..20 {
                h.advance(ide_server::SELECTION_DEBOUNCE);
                std::thread::sleep(Duration::from_millis(5));
            }
            let uri = |path: &Path| ned_platform::file_uri::from_path(path).expect("a file URI");
            for (id, arguments) in [
                (3, json!({ "uri": uri(&link) })),
                (4, json!({ "uri": uri(&h.path(".env")) })),
                (5, json!({})),
            ] {
                claude.send(&json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call",
                    "params": { "name": "getDiagnostics", "arguments": arguments } }));
                let (reply, earlier) = answer(&mut h, &claude, id);
                assert_eq!(reply["result"]["content"][0]["text"], "[]", "{arguments}");
                assert!(!format!("{earlier:?}").contains("private"), "{earlier:?}");
                assert!(!format!("{earlier:?}").contains("settings"), "{earlier:?}");
            }
        }

        #[test]
        fn a_diff_of_a_file_on_another_host_is_refused() {
            let mut h = harness();
            let (server, port) = start(&mut h);
            let claude = claude(&h, &server, port);
            handshake(&mut h, &claude, u32::MAX);
            // The SSH path is relative on Windows. UNC paths look local elsewhere.
            let path = if ned_platform::RUNNING_ON_WINDOWS {
                "//nowhere.invalid/share/app.conf"
            } else {
                "/ssh:nowhere.invalid:/etc/app.conf"
            };
            open_diff(&claude, 7, Path::new(path), "x\n");
            let (reply, _) = answer(&mut h, &claude, 7);
            assert!(
                reply["error"]["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("this machine")),
                "{reply}"
            );
        }

        #[test]
        fn the_review_of_a_diff_outside_claudes_project_is_closed_to_agents() {
            let mut h = harness();
            let (server, port) = start(&mut h);
            let process = stand_in(h.fixture().dir());
            let claude = claude(&h, &server, port);
            handshake(&mut h, &claude, process.0.id());
            let hello = h.path("hello.py");
            visit(&mut h, &hello);
            until(&mut h, "Claude's project is known", |h| {
                h.advance(ide_server::SELECTION_DEBOUNCE);
                claude
                    .next(Duration::from_millis(2))
                    .filter(|m| m["method"] == "selection_changed")
            });
            let elsewhere = h.isolation().root().join("elsewhere");
            std::fs::create_dir_all(&elsewhere).expect("a directory");
            let notes = elsewhere.join("notes.txt");
            std::fs::write(&notes, "another project's\n").expect("written");
            h.fixture().write("own.txt", "the project's\n").expect("written");
            for (id, path, closed) in [(7, &notes, true), (8, &h.path("own.txt"), false)] {
                open_diff(&claude, id, path, "x\n");
                let b = until(&mut h, "the review shows", review);
                h.settle();
                let view = h.update(|cx| {
                    let views = cx.editor().ext.get::<ned_core::api_registry::ApiViews>();
                    views.expect("the views").latest()
                });
                let snap = view.buffers.get(b).expect("the review");
                let text = snap.text.slice(0..snap.text.len()).to_cow();
                assert!(text.contains("project's"), "{path:?}");
                assert_eq!(
                    ned_api::methods::buffer::hidden(snap),
                    closed.then_some(path.as_path())
                );
                decide(&mut h, false);
                answer(&mut h, &claude, id);
            }
        }
    }

    mod golden {
        use std::path::{Path, PathBuf};

        use ned_core::diagnostics::store::{DiagSource, Diagnostic, Severity};
        use serde_json::{Value as Json, json};

        use super::editor::*;

        fn runs() -> PathBuf {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/data/oracles/ide/runs")
        }

        fn goldens() -> PathBuf {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/data/claude/golden")
        }

        struct Frame {
            dir: String,
            msg: Json,
        }

        fn frames(run: &str) -> Vec<Frame> {
            let text = std::fs::read_to_string(runs().join(run).join("ide.jsonl")).expect("the capture");
            text.lines()
                .map(|line| {
                    let frame: Json = serde_json::from_str(line).expect("a frame");
                    Frame {
                        dir: frame["dir"].as_str().unwrap_or_default().to_owned(),
                        msg: frame["msg"].clone(),
                    }
                })
                .collect()
        }

        fn captured_project(frames: &[Frame]) -> String {
            frames
                .iter()
                .find(|f| f.dir == "lockfile")
                .and_then(|f| f.msg["content"]["workspaceFolders"][0].as_str())
                .expect("the lockfile's folder")
                .to_owned()
        }

        fn captured_answer(frames: &[Frame], id: &Json) -> Option<Json> {
            frames
                .iter()
                .find(|f| f.dir == "out" && f.msg.get("method").is_none() && &f.msg["id"] == id)
                .map(|f| f.msg.clone())
        }

        fn with_the_probes_diagnostic(h: &mut Harness) {
            let b = visit(h, &h.path("hello.py"));
            h.update(|cx| {
                cx.editor().diagnostics.replace(
                    b,
                    DiagSource::Checker(name("ned-probe")),
                    None,
                    vec![Diagnostic {
                        range: 4..5,
                        severity: Severity::Warning,
                        message: name("probe: unused variable `x`"),
                        source: name("ned-probe"),
                        code: Some(name("W001")),
                        tags: Default::default(),
                        item: None,
                    }],
                );
            });
        }

        /// Returns the replies and the IDs of the `openDiff` requests.
        /// Goldens use `$PROJ` and `$VERSION` so they survive changes of directory and build version.
        fn replay(run: &str) -> (Vec<Json>, Vec<Json>) {
            let frames = frames(run);
            let captured = captured_project(&frames);
            let mut h = harness();
            // The project as it stands in JSON text (a Windows path's backslashes escaped).
            let project = Json::from(h.fixture().dir().display().to_string()).to_string();
            let project = project.trim_matches('"').to_owned();
            // Its URI (`file:///C:/…` on Windows, where the path does not start with `/`).
            let project_uri =
                ned_platform::file_uri::from_path(h.fixture().dir()).expect("the project's URI");
            with_the_probes_diagnostic(&mut h);
            let (server, port) = start(&mut h);
            let claude = claude(&h, &server, port);
            let mut answers = Vec::new();
            let mut diffs = Vec::new();
            for frame in frames.iter().filter(|f| f.dir == "in") {
                let mut message: Json = serde_json::from_str(
                    &frame
                        .msg
                        .to_string()
                        .replace(&format!("file://{captured}"), &project_uri)
                        .replace(&captured, &project),
                )
                .expect("json");
                if message["method"] == "ide_connected" {
                    // The captured PID could now belong to an unrelated process.
                    message["params"]["pid"] = json!(u32::MAX);
                }
                claude.send(&message);
                let Some(id) = message
                    .get("id")
                    .cloned()
                    .filter(|_| message.get("method").is_some())
                else {
                    continue;
                };
                let id_number = id.as_u64().expect("a numbered request");
                if message["params"]["name"] == "openDiff" {
                    diffs.push(id.clone());
                    let then = captured_answer(&frames, &id).expect("the capture answered it");
                    let kept = then["result"]["content"][0]["text"] == "FILE_SAVED";
                    decide(&mut h, kept);
                }
                let (found, others) = answer(&mut h, &claude, id_number);
                answers.extend(others);
                answers.push(found);
            }
            claude.close();
            let text = Json::Array(answers)
                .to_string()
                .replace(&project_uri, "file://$PROJ")
                .replace(&project, "$PROJ");
            let version = format!("\"version\":\"{}\"", env!("CARGO_PKG_VERSION"));
            let text = text.replace(&version, "\"version\":\"$VERSION\"");
            (serde_json::from_str::<Vec<Json>>(&text).expect("json"), diffs)
        }

        fn check(run: &str) {
            let (answers, diffs) = replay(run);
            let frames = frames(run);
            for answer in answers.iter().filter(|a| diffs.contains(&a["id"])) {
                let first = answer["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap_or_default();
                assert!(
                    first == "FILE_SAVED" || first == "DIFF_REJECTED",
                    "{run}: never {first}: {answer}"
                );
            }
            for answer in &answers {
                let then = captured_answer(&frames, &answer["id"]);
                let first = |m: &Json| m["result"]["content"][0]["text"].as_str().map(str::to_owned);
                if let Some(then) = then
                    && first(&then).is_some_and(|t| t == "FILE_SAVED" || t == "DIFF_REJECTED")
                {
                    assert_eq!(
                        first(answer),
                        first(&then),
                        "{run}: the diff is decided as then: {answer}"
                    );
                }
            }
            for request in frames
                .iter()
                .filter(|f| f.dir == "in" && f.msg.get("id").is_some())
            {
                assert!(
                    answers.iter().any(|a| a["id"] == request.msg["id"]),
                    "{run}: request {} is answered",
                    request.msg["id"]
                );
            }
            let golden = goldens().join(format!("{run}.jsonl"));
            let lines: String = answers.into_iter().map(golden_line).collect();
            if std::env::var_os("NED_BLESS").is_some_and(|v| v == "1") {
                std::fs::create_dir_all(goldens()).expect("the golden directory");
                std::fs::write(&golden, &lines).expect("the golden is written");
                return;
            }
            let expected = std::fs::read_to_string(&golden).unwrap_or_else(|e| {
                panic!(
                    "cannot read {} ({e}); bless it with NED_BLESS=1",
                    golden.display()
                )
            });
            assert_eq!(
                lines,
                expected,
                "{run}: ned's answers differ from {}",
                golden.display()
            );
        }

        /// Use the same object order with or without serde_json's `preserve_order`. Text from a tool
        /// (including the JSON in `getDiagnostics`) must still match the golden byte for byte.
        fn golden_line(mut answer: Json) -> String {
            answer.sort_all_objects();
            format!("{answer}\n")
        }

        #[test]
        fn a_golden_line_keeps_json_text_apart_from_json() {
            assert_eq!(
                golden_line(json!({"x": 1, "text": {"b": [2], "a": 1}})),
                golden_line(json!({"text": {"a": 1, "b": [2]}, "x": 1})),
            );
            for (text, other) in [
                ("[]", json!([])),
                ("{}", json!({})),
                (r#"{"a":1}"#, json!(r#"{"a":"1"}"#)),
                (r#"{"a":1,"b":2}"#, json!(r#"{"b":2,"a":1}"#)),
            ] {
                assert_ne!(
                    golden_line(json!({"text": text})),
                    golden_line(json!({"text": other}))
                );
            }
        }

        #[test]
        fn answers_match_the_recorded_runs() {
            for run in ["r1", "r2", "r3", "r4", "r5", "r6", "r7", "r8", "r9"] {
                check(run);
            }
        }

        fn shape(value: &Json) -> Json {
            match value {
                Json::Object(map) => Json::Object(map.iter().map(|(k, v)| (k.clone(), shape(v))).collect()),
                Json::Array(items) => Json::Array(items.iter().map(shape).collect()),
                Json::String(_) => json!("string"),
                Json::Number(_) => json!("number"),
                Json::Bool(_) => json!("bool"),
                Json::Null => Json::Null,
            }
        }

        #[test]
        fn r1_notifications_have_the_shape_claude_read() {
            use ned_agents::claude::mcp;
            let frames = frames("r1");
            let sent = |method: &str| {
                frames
                    .iter()
                    .find(|f| f.dir == "out" && f.msg["method"] == method)
                    .map(|f| f.msg["params"].clone())
                    .expect("the probe sent it")
            };
            let path = Path::new("/p/hello.py");
            let text = ned_text::Text::from(HELLO);
            let selection = mcp::selection_params(path, &text, 6, 15, 16 * 1024).expect("in the text");
            let then = sent("selection_changed");
            assert_eq!(
                shape(&selection),
                shape(&then),
                "ned's {selection} against {then}"
            );
            let mention = mcp::mention_params(path, Some((1, 2))).expect("a UTF-8 path");
            let then = sent("at_mentioned");
            assert_eq!(shape(&mention), shape(&then), "ned's {mention} against {then}");
        }
    }
}
