// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Expose ned-api as MCP tools over stdio. The editor identifies the agent by process ancestry.
//! Tool failures set `isError`. Malformed calls are protocol errors and rejected proposals are
//! normal review outcomes. Leave `server/discover` unhandled so clients fall back to `initialize`.

use std::ffi::OsString;
use std::io::Read as _;
use std::path::Path;
use std::sync::Arc;

use futures_util::future::{self, BoxFuture};
use ned_api_proto::client::Client;
use ned_api_proto::errors::exit;
use ned_api_proto::methods::absolute_path;
use ned_platform::path::shown;
use ned_rpc::framing::ndjson;
use ned_rpc::{
    CloseReason, Dialect, Incoming, Limits, Notification, Peer, PeerConfig, RawJson, Reply, Request, RpcError,
};
use serde::Deserialize;
use serde_json::{Value as Json, json};
use tokio::sync::{Mutex, mpsc};
use tokio_util::bytes::Bytes;
use tokio_util::io::StreamReader;

use crate::probe;

/// The first version is the fallback.
const VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];

const READ_CHUNK: usize = 64 * 1024;

struct Tool {
    name: &'static str,
    description: &'static str,
    schema: fn() -> Json,
    read_only: bool,
}

fn object(properties: Json, required: &[&str]) -> Json {
    json!({ "type": "object", "properties": properties, "required": required })
}

const TOOLS: [Tool; 9] = [
    Tool {
        name: "ned_open_file",
        description: "Show a file in the editor at a line and column (from 1), without taking the user's focus.",
        schema: || {
            object(
                json!({ "path": { "type": "string" }, "line": { "type": "integer" }, "col": { "type": "integer" } }),
                &["path"],
            )
        },
        read_only: true,
    },
    Tool {
        name: "ned_selection",
        description: "What the user selected in the editor: the focused buffer, its selections and the selected text.",
        schema: || object(json!({}), &[]),
        read_only: true,
    },
    Tool {
        name: "ned_diagnostics",
        description: "The diagnostics the editor shows (language servers, compilers), of one file or of every buffer.",
        schema: || {
            object(
                json!({ "path": { "type": "string" }, "severity": { "type": "string", "enum": ["error", "warning", "info", "hint"] } }),
                &[],
            )
        },
        read_only: true,
    },
    Tool {
        name: "ned_buffers",
        description: "The editor's buffers: their files, modes, revisions and whether they have unsaved changes.",
        schema: || object(json!({ "modified_only": { "type": "boolean" } }), &[]),
        read_only: true,
    },
    Tool {
        name: "ned_read_buffer",
        description: "A buffer's text as the editor holds it, unsaved changes included, or its lines start_line to end_line (from 1).",
        schema: || {
            object(
                json!({ "path": { "type": "string" }, "start_line": { "type": "integer" }, "end_line": { "type": "integer" } }),
                &["path"],
            )
        },
        read_only: true,
    },
    Tool {
        name: "ned_propose_edit",
        description: "Propose a file's new text for the user to review; answers once they accept, edit or reject it.",
        schema: || {
            object(
                json!({ "path": { "type": "string" }, "new_text": { "type": "string" }, "title": { "type": "string" } }),
                &["path", "new_text"],
            )
        },
        read_only: false,
    },
    Tool {
        name: "ned_show_locations",
        description: "Show a list of locations (findings, review comments) the user can step through.",
        schema: || {
            let item = object(
                json!({ "path": { "type": "string" }, "line": { "type": "integer" }, "col": { "type": "integer" }, "text": { "type": "string" } }),
                &["path", "line"],
            );
            object(
                json!({ "title": { "type": "string" }, "items": { "type": "array", "items": item } }),
                &["items"],
            )
        },
        read_only: false,
    },
    Tool {
        name: "ned_notify",
        description: "Notify the user (when they asked to be told).",
        schema: || {
            object(
                json!({ "title": { "type": "string" }, "body": { "type": "string" } }),
                &["title"],
            )
        },
        read_only: false,
    },
    Tool {
        name: "ned_checkpoint",
        description: "Record the project's files as a checkpoint the user can review and restore.",
        schema: || object(json!({ "label": { "type": "string" } }), &[]),
        read_only: false,
    },
];

pub fn tools() -> Json {
    let tools: Vec<Json> = TOOLS
        .iter()
        .map(|t| {
            json!({
                "name": t.name,
                "description": t.description,
                "inputSchema": (t.schema)(),
                "annotations": { "readOnlyHint": t.read_only },
            })
        })
        .collect();
    json!({ "tools": tools })
}

pub fn initialize_result(requested: Option<&str>) -> Json {
    let version = requested.filter(|v| VERSIONS.contains(v)).unwrap_or(VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": {} },
        "serverInfo": { "name": "ned", "version": env!("CARGO_PKG_VERSION") },
    })
}

#[derive(Deserialize)]
struct Call {
    name: String,
    #[serde(default)]
    arguments: Json,
}

pub fn method_of(tool: &str, args: &Json, cwd: &Path) -> Result<(&'static str, Json), RpcError> {
    let text = |name: &str| args.get(name).and_then(Json::as_str);
    let number = |name: &str| {
        args.get(name)
            .and_then(Json::as_u64)
            .and_then(|n| u32::try_from(n).ok())
    };
    // Agents count lines and columns from 1; ned-api from 0.
    let from_one = |name: &str| number(name).map(|n| n.saturating_sub(1));
    let resolve = |file: &str| {
        let path = absolute_path(Path::new(file), cwd);
        if ned_platform::path::is_drive_relative(&path) {
            return Err(RpcError::invalid_params(format!("Cannot resolve {file}")));
        }
        Ok(shown(&path).into_owned())
    };
    let path = || {
        text("path")
            .ok_or_else(|| RpcError::invalid_params(format!("{tool} needs path")))
            .and_then(resolve)
    };
    Ok(match tool {
        "ned_open_file" => (
            "file.open",
            json!({ "path": path()?, "line": from_one("line"), "col": from_one("col"), "focus": false }),
        ),
        "ned_selection" => ("selection.get", json!({})),
        "ned_diagnostics" => {
            let file = text("path").map(resolve).transpose()?;
            (
                "diagnostics.get",
                json!({ "path": file, "severity": text("severity") }),
            )
        }
        "ned_buffers" => (
            "buffer.list",
            json!({ "modified": args.get("modified_only").and_then(Json::as_bool).unwrap_or(false) }),
        ),
        "ned_read_buffer" => (
            "buffer.read",
            json!({ "path": path()?, "start_line": from_one("start_line"), "end_line": number("end_line") }),
        ),
        "ned_propose_edit" => {
            let new_text = text("new_text")
                .ok_or_else(|| RpcError::invalid_params("ned_propose_edit needs new_text"))?;
            (
                "review.propose",
                json!({ "path": path()?, "text": new_text, "title": text("title") }),
            )
        }
        "ned_show_locations" => {
            let items = args
                .get("items")
                .and_then(Json::as_array)
                .ok_or_else(|| RpcError::invalid_params("ned_show_locations needs items"))?;
            let items = items
                .iter()
                .map(|item| {
                    let at = |name: &str| item.get(name).and_then(Json::as_u64).map(|n| n.saturating_sub(1));
                    let (Some(file), Some(line)) =
                        (item.get("path").and_then(Json::as_str).filter(|p| !p.is_empty()), at("line"))
                    else {
                        return Err(RpcError::invalid_params(
                            "ned_show_locations needs a path and a line for every item",
                        ));
                    };
                    Ok(json!({ "path": resolve(file)?, "line": line, "col": at("col"), "text": item.get("text") }))
                })
                .collect::<Result<Vec<Json>, RpcError>>()?;
            (
                "locations.show",
                json!({ "title": text("title").unwrap_or("Locations"), "items": items }),
            )
        }
        "ned_notify" => {
            let title = text("title").ok_or_else(|| RpcError::invalid_params("ned_notify needs a title"))?;
            ("notify.show", json!({ "title": title, "body": text("body") }))
        }
        "ned_checkpoint" => (
            "checkpoint.create",
            json!({ "path": shown(cwd), "label": text("label") }),
        ),
        other => return Err(RpcError::invalid_params(format!("Unknown tool: {other}"))),
    })
}

/// ned-api treats missing fields as unset.
fn without_nulls(mut value: Json) -> Json {
    if let Json::Object(map) = &mut value {
        map.retain(|_, v| !v.is_null());
    }
    value
}

fn tool_result(text: &str, is_error: bool) -> Json {
    json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
}

type Editor = Arc<Mutex<Option<Arc<Client>>>>;

fn connection_failure(failure: probe::Failure) -> Json {
    let message = match failure {
        probe::Failure::NoInstance(_) => "no running editor hosts this agent".to_owned(),
        probe::Failure::WorkingDirectory(err) => err.to_string(),
        probe::Failure::Call(err) => err.to_string(),
    };
    tool_result(&format!("ned: {message}"), true)
}

struct Server {
    editor: Editor,
    socket: Option<Arc<Path>>,
}

impl Server {
    async fn call(editor: Editor, socket: Option<Arc<Path>>, call: Call) -> Result<Json, RpcError> {
        let cwd = ned_platform::dirs::launch_dir().unwrap_or_default();
        let (method, params) = method_of(&call.name, &call.arguments, &cwd)?;
        // Serialize connection setup only. Once sent, a tool call must never be replayed.
        let client = {
            let mut cached = editor.lock().await;
            match cached.as_ref().filter(|c| !c.is_closed()) {
                Some(client) => Arc::clone(client),
                None => match probe::connect(socket.as_deref()).await {
                    Ok(client) => Arc::clone(cached.insert(Arc::new(client))),
                    Err(err) => return Ok(connection_failure(err)),
                },
            }
        };
        let params = RawJson::encode(&without_nulls(params)).map_err(RpcError::internal)?;
        Ok(match client.call(method, Some(params)).await {
            Ok(answer) => tool_result(&String::from_utf8_lossy(answer.as_bytes()), false),
            Err(err) => {
                let message = err
                    .remote()
                    .map_or_else(|| err.to_string(), |remote| remote.message.clone());
                tool_result(&format!("ned: {message}"), true)
            }
        })
    }
}

impl Incoming for Server {
    fn request(
        &self,
        _peer: &Peer,
        request: Request,
        _cancel: ned_base::CancelToken,
    ) -> BoxFuture<'static, Reply> {
        let (editor, socket) = (Arc::clone(&self.editor), self.socket.clone());
        Box::pin(async move {
            let answer = match request.method.as_str() {
                "initialize" => {
                    let asked: Option<Json> = request.params.as_ref().and_then(|p| p.decode().ok());
                    let version = asked
                        .as_ref()
                        .and_then(|p| p.get("protocolVersion"))
                        .and_then(Json::as_str);
                    initialize_result(version)
                }
                "ping" => json!({}),
                "tools/list" => tools(),
                "tools/call" => {
                    let call: Call = request.params()?;
                    Server::call(editor, socket, call).await?
                }
                "resources/list" => json!({ "resources": [] }),
                "prompts/list" => json!({ "prompts": [] }),
                other => return Err(RpcError::method_not_found(other)),
            };
            RawJson::encode(&answer).map_err(RpcError::internal)
        })
    }

    fn notification(&self, _peer: &Peer, _notification: Notification) -> BoxFuture<'static, ()> {
        Box::pin(future::ready(()))
    }
}

/// Blocking reads would stall the single-threaded runtime.
fn stdin_chunks() -> mpsc::Receiver<std::io::Result<Bytes>> {
    let (tx, rx) = mpsc::channel(16);
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin();
        let mut buf = vec![0; READ_CHUNK];
        loop {
            let chunk = match stdin.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => Ok(Bytes::copy_from_slice(&buf[..n])),
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => Err(err),
            };
            let failed = chunk.is_err();
            if tx.blocking_send(chunk).is_err() || failed {
                return;
            }
        }
    });
    rx
}

fn serve<R, W>(rt: &tokio::runtime::Handle, reader: R, writer: W, socket: Option<Arc<Path>>) -> Peer
where
    R: futures_util::Stream<Item = Result<Bytes, ned_rpc::FrameError>> + Send + 'static,
    W: ned_rpc::FrameWrite + 'static,
{
    let server = Server {
        editor: Editor::default(),
        socket,
    };
    // Allow time for pending calls, such as a review the user still has open.
    let config =
        PeerConfig::new("mcp", Dialect::MCP, Limits::API).with_eof_grace(std::time::Duration::from_secs(5));
    Peer::start(rt, config, reader, writer, server)
}

/// Input EOF can precede the last write. Check both sides once all queued replies have drained.
async fn finish(peer: &Peer) -> Option<CloseReason> {
    match peer.closed().await {
        reason @ (CloseReason::Io { .. } | CloseReason::Stalled) => Some(reason),
        _ => peer.write_error().cloned(),
    }
}

pub fn main(args: &[OsString]) -> i32 {
    if !args.is_empty() {
        return crate::usage("mcp takes no arguments");
    }
    if let Err(code) = probe::release_cwd("ned mcp") {
        return code;
    }
    let Ok(rt) = probe::runtime() else {
        return exit::FAILED;
    };
    let reason = rt.block_on(async {
        let chunks = futures_util::stream::unfold(stdin_chunks(), |mut rx| async move {
            rx.recv().await.map(|c| (c, rx))
        });
        let reader = ndjson::reader(StreamReader::new(chunks), &Limits::API);
        // Tokio sends one stdout write at a time to its blocking pool. The RPC queue bounds the rest.
        let writer = ndjson::writer(tokio::io::stdout());
        let peer = serve(&tokio::runtime::Handle::current(), reader, writer, None);
        finish(&peer).await
    });
    // A blocked pipe can outlive the peer's close timeout.
    rt.shutdown_background();
    if let Some(reason) = reason {
        eprintln!("ned mcp: {reason}");
        return exit::FAILED;
    }
    exit::OK
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn closing_output_after_stdin_eof_loses_a_queued_mcp_reply() {
        use tokio::io::AsyncWriteExt as _;
        let (mut agent, ours) = tokio::io::duplex(128);
        let (read, write) = tokio::io::split(ours);
        let peer = serve(
            &tokio::runtime::Handle::current(),
            ndjson::reader(read, &Limits::API),
            ndjson::writer(write),
            None,
        );
        agent
            .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"tools/list\",\"id\":1}\n")
            .await
            .unwrap();
        agent.shutdown().await.unwrap();
        // The list exceeds the pipe capacity. Wait for EOF to start the drain before closing the reader.
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !peer.is_closed() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        drop(agent);
        assert!(matches!(finish(&peer).await, Some(CloseReason::Io { .. })));
        assert_eq!(peer.closed().await, CloseReason::Eof);
    }

    #[test]
    fn every_file_tool_resolves_parents_from_the_launch_directory() {
        let cwd = Path::new("/repo/sub");
        let args = json!({ "path": "../x.rs", "new_text": "x" });
        for tool in [
            "ned_open_file",
            "ned_read_buffer",
            "ned_diagnostics",
            "ned_propose_edit",
        ] {
            let (_, params) = method_of(tool, &args, cwd).unwrap();
            assert_eq!(params["path"], "/repo/x.rs", "{tool}");
        }
        let items = json!({ "items": [{ "path": "../x.rs", "line": 1 }] });
        let (_, params) = method_of("ned_show_locations", &items, cwd).unwrap();
        assert_eq!(params["items"][0]["path"], "/repo/x.rs");
    }

    #[test]
    fn tools_map_to_methods_counting_from_zero() {
        let cwd = Path::new("/p");
        let (method, params) =
            method_of("ned_open_file", &json!({ "path": "src/a.rs", "line": 2 }), cwd).expect("a call");
        assert_eq!(method, "file.open");
        assert_eq!(
            without_nulls(params),
            json!({ "path": "/p/src/a.rs", "line": 1, "focus": false })
        );
        let (method, params) = method_of(
            "ned_read_buffer",
            &json!({ "path": "/q/b.rs", "start_line": 3, "end_line": 4 }),
            cwd,
        )
        .expect("a call");
        assert_eq!(
            (
                method,
                params["path"].clone(),
                params["start_line"].clone(),
                params["end_line"].clone()
            ),
            ("buffer.read", json!("/q/b.rs"), json!(2), json!(4))
        );
        let (method, params) = method_of(
            "ned_show_locations",
            &json!({ "title": "Review", "items": [{ "path": "a.rs", "line": 10, "col": 5, "text": "unused" }] }),
            cwd,
        )
        .expect("a call");
        assert_eq!(method, "locations.show");
        assert_eq!(
            params["items"][0],
            json!({ "path": "/p/a.rs", "line": 9, "col": 4, "text": "unused" })
        );
        let (method, params) = method_of(
            "ned_propose_edit",
            &json!({ "path": "a.rs", "new_text": "x\n" }),
            cwd,
        )
        .expect("a call");
        assert_eq!((method, params["text"].clone()), ("review.propose", json!("x\n")));
        assert_eq!(
            method_of("ned_checkpoint", &json!({}), cwd).expect("a call").0,
            "checkpoint.create"
        );
        assert!(method_of("ned_eval", &json!({}), cwd).is_err());
        assert!(method_of("ned_open_file", &json!({}), cwd).is_err());
        for item in [
            json!({ "line": 3 }),
            json!({ "path": "a.rs" }),
            json!({ "path": "", "line": 1 }),
        ] {
            assert!(
                method_of("ned_show_locations", &json!({ "items": [item] }), cwd).is_err(),
                "{item}"
            );
        }
    }

    struct Agent {
        input: tokio::io::WriteHalf<tokio::io::DuplexStream>,
        output: std::sync::mpsc::Receiver<Json>,
    }

    fn mcp(h: &mut ned_app::headless::Harness) -> (Agent, Peer) {
        use ned_app::headless::ext;
        use tokio::io::AsyncBufReadExt as _;
        let started = ext::api::call(h, "start", Vec::new()).expect("the API server starts");
        let ned_core::value::Value::Map(info) = started else {
            panic!("the server's endpoint");
        };
        let Some(ned_core::value::Value::Str(socket)) = info.get("socket") else {
            panic!("its socket");
        };
        let socket: Arc<Path> = Arc::from(Path::new(&**socket));
        let rt = h.services_runtime().handle().clone();
        let (agent, ours) = tokio::io::duplex(1 << 16);
        let (ours_read, ours_write) = tokio::io::split(ours);
        let (agent_read, input) = tokio::io::split(agent);
        let peer = {
            let _entered = rt.enter();
            serve(
                &rt,
                ndjson::reader(ours_read, &Limits::API),
                ndjson::writer(ours_write),
                Some(socket),
            )
        };
        let (tx, output) = std::sync::mpsc::channel();
        rt.spawn(async move {
            let mut lines = tokio::io::BufReader::new(agent_read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if tx
                    .send(serde_json::from_str(&line).expect("one JSON message a line"))
                    .is_err()
                {
                    return;
                }
            }
        });
        (Agent { input, output }, peer)
    }

    fn send(h: &ned_app::headless::Harness, agent: &mut Agent, message: &Json) {
        use tokio::io::AsyncWriteExt as _;
        let line = format!("{message}\n");
        h.services_runtime()
            .block_on(agent.input.write_all(line.as_bytes()))
            .expect("written");
    }

    fn answer(h: &mut ned_app::headless::Harness, agent: &Agent, id: &Json) -> Json {
        let started = std::time::Instant::now();
        loop {
            h.settle();
            if let Ok(answer) = agent.output.recv_timeout(std::time::Duration::from_millis(5)) {
                assert_eq!(&answer["id"], id, "{answer}");
                return answer;
            }
            assert!(
                started.elapsed() < std::time::Duration::from_secs(20),
                "no answer to {id}"
            );
        }
    }

    /// Claude Code 2.1.296 session from `tests/data/oracles/ide/runs/r9/mcp.jsonl`.
    #[test]
    fn the_captured_plugin_session_is_served() {
        use ned_app::headless::{Harness, HarnessOpts, ext};
        let capture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/data/oracles/ide/runs/r9/mcp.jsonl");
        let frames: Vec<Json> = std::fs::read_to_string(capture)
            .expect("the capture")
            .lines()
            .map(|line| serde_json::from_str(line).expect("a frame"))
            .collect();
        let captured = frames[0]["env"]["CLAUDE_PROJECT_DIR"]
            .as_str()
            .expect("the captured project")
            .to_owned();
        let mut h = Harness::new(HarnessOpts {
            services: ext::services("api"),
            files: vec![("hello.py".to_owned(), "x = 1\nprint(x)\n".to_owned())],
            ..HarnessOpts::default()
        })
        .expect("a harness");
        // `/` separators keep the path a JSON string as it is on Windows too.
        let project = shown(h.fixture().dir()).into_owned();
        let (mut agent, peer) = mcp(&mut h);
        let mut answers = Vec::new();
        for frame in frames.iter().filter(|f| f["dir"] == "in") {
            let moved = frame["msg"].to_string().replace(&captured, &project);
            let message: Json = serde_json::from_str(&moved).expect("JSON");
            send(&h, &mut agent, &message);
            if let Some(id) = message.get("id") {
                answers.push((message["method"].clone(), answer(&mut h, &agent, id)));
            }
        }
        let by = |method: &str| {
            answers
                .iter()
                .find(|(m, _)| m == method)
                .map(|(_, a)| a.clone())
                .expect("answered")
        };
        let discover = by("server/discover");
        assert_eq!(discover["id"], "server-discover-probe-1", "a string id is echoed");
        assert_eq!(
            discover["error"]["code"], -32601,
            "Claude falls back to initialize: {discover}"
        );
        let init = by("initialize");
        assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
        assert_eq!(init["result"]["serverInfo"]["name"], "ned");
        assert_eq!(
            by("tools/list")["result"]["tools"].as_array().map(Vec::len),
            Some(TOOLS.len())
        );
        let opened = by("tools/call");
        assert_eq!(
            opened["result"]["isError"], false,
            "a call with `_meta` is served: {opened}"
        );
        peer.close();
    }

    #[test]
    fn a_new_call_reconnects_after_the_editor_closes() {
        use ned_app::headless::{Harness, HarnessOpts, ext};
        let mut h = Harness::new(HarnessOpts {
            services: ext::services("api"),
            ..HarnessOpts::default()
        })
        .unwrap();
        let ned_core::value::Value::Map(info) = ext::api::call(&mut h, "start", Vec::new()).unwrap() else {
            panic!("the editor address");
        };
        let socket: Arc<Path> = Arc::from(Path::new(info["socket"].as_str().unwrap()));
        let editor = Editor::default();
        for _ in 0..2 {
            let call = Call {
                name: "ned_buffers".into(),
                arguments: json!({}),
            };
            let task = h.services_runtime().spawn(Server::call(
                Arc::clone(&editor),
                Some(Arc::clone(&socket)),
                call,
            ));
            h.wait_for(|_| task.is_finished(), std::time::Duration::from_secs(5))
                .unwrap();
            let result = h.services_runtime().block_on(task).unwrap().unwrap();
            assert_eq!(result["isError"], false, "{result}");
            editor.blocking_lock().as_ref().unwrap().close();
        }
    }
}
