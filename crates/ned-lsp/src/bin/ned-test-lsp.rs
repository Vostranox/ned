// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `ned-test-lsp`: the scripted fake language server of the engine's and the editor's tests.
//! `--encoding utf-16` simulates a server that omits the encoding from its reply.
//! For grouped `--progress-flood` counts, send `ned-test/startProgress` to begin
//! and `ned-test/resumeProgress` between groups.
//! The resume reply waits for the first report of the next group.

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use futures_util::future::{self, BoxFuture};
use futures_util::stream::{self, Stream};
use futures_util::{FutureExt, StreamExt};
use ned_base::{CancelToken, ErrorKind};
use ned_lsp::lsp_types::{
    CompletionItem, CompletionItemKind, CompletionList, CompletionOptions, Diagnostic,
    DidChangeTextDocumentParams, DidCloseTextDocumentParams, DidOpenTextDocumentParams, Documentation,
    ExecuteCommandParams, InitializeParams, InitializeResult, MarkupContent, MarkupKind, Position,
    PositionEncodingKind, ServerCapabilities, ServerInfo, TextDocumentSyncCapability, TextDocumentSyncKind,
    TextEdit,
};
use ned_lsp::sync::apply_changes;
use ned_lsp::{LspRange, PositionEncoding, PositionWalker};
use ned_rpc::framing::content_length::{ContentLengthDecoder, Header};
use ned_rpc::framing::decode_chunks;
use ned_rpc::{
    Dialect, Frame, FrameError, FrameWrite, Incoming, Limits, Notification, Peer, PeerConfig, PeerError,
    RawJson, Reply, Request, RpcError,
};
use ned_text::Text;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::bytes::Bytes;

const CRASH: i32 = 3;

#[derive(Clone, Debug)]
struct Script {
    encoding: Encoding,
    sync: TextDocumentSyncKind,
    items: usize,
    stalls: HashMap<String, Duration>,
    /// Tests create the file after inspecting the client with the request still pending.
    holds: HashMap<String, PathBuf>,
    /// Validate recordings once so even large replies go straight onto the wire.
    answers: HashMap<String, RawJson>,
    capabilities: serde_json::Map<String, Value>,
    crash_on: Option<String>,
    crash_after: Option<Duration>,
    /// The delay starts when `initialize` arrives, so process startup time does not count.
    stop_reading_after: Option<Duration>,
    progress_flood: Vec<usize>,
    stderr_flood: usize,
    garbage_after: Option<Duration>,
    ignore_cancel: bool,
    /// Ignore `shutdown`, `exit` and EOF to exercise the client's kill policy.
    hang: bool,
    log_requests: bool,
    /// Scripted progress still runs in quiet mode.
    quiet: bool,
    stderr: Option<String>,
    /// Inclusive, zero-based line ranges.
    inactive: Vec<(u32, u32)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Encoding {
    Negotiate,
    Only16,
    Forced(PositionEncoding),
}

impl Script {
    fn parse(mut args: impl Iterator<Item = String>) -> Result<Script, String> {
        let mut script = Script {
            encoding: Encoding::Negotiate,
            sync: TextDocumentSyncKind::INCREMENTAL,
            items: 100,
            stalls: HashMap::new(),
            holds: HashMap::new(),
            answers: HashMap::new(),
            capabilities: serde_json::Map::new(),
            crash_on: None,
            crash_after: None,
            stop_reading_after: None,
            progress_flood: Vec::new(),
            stderr_flood: 0,
            garbage_after: None,
            ignore_cancel: false,
            hang: false,
            log_requests: false,
            quiet: false,
            stderr: None,
            inactive: Vec::new(),
        };
        while let Some(arg) = args.next() {
            let mut value = || args.next().ok_or(format!("{arg} needs a value"));
            match arg.as_str() {
                "--encoding" => {
                    script.encoding = match value()?.as_str() {
                        "negotiate" => Encoding::Negotiate,
                        "utf-16" => Encoding::Only16,
                        "utf-8" => Encoding::Forced(PositionEncoding::Utf8),
                        "utf-32" => Encoding::Forced(PositionEncoding::Utf32),
                        other => return Err(format!("no encoding {other}")),
                    }
                }
                "--sync" => {
                    script.sync = match value()?.as_str() {
                        "incremental" => TextDocumentSyncKind::INCREMENTAL,
                        "full" => TextDocumentSyncKind::FULL,
                        "none" => TextDocumentSyncKind::NONE,
                        other => return Err(format!("no sync kind {other}")),
                    }
                }
                "--items" => script.items = value()?.parse().map_err(|e| format!("--items: {e}"))?,
                "--stop-reading-after" => {
                    let ms = value()?.parse().map_err(|e| format!("{arg}: {e}"))?;
                    script.stop_reading_after = Some(Duration::from_millis(ms));
                }
                "--progress-flood" => {
                    script.progress_flood = value()?
                        .split(',')
                        .map(|n| n.parse().map_err(|e| format!("{arg}: {e}")))
                        .collect::<Result<_, _>>()?;
                    if script.progress_flood.len() > 1 && script.progress_flood.contains(&0) {
                        return Err("progress groups must be nonempty".into());
                    }
                }
                "--stderr-flood" => {
                    script.stderr_flood = value()?.parse().map_err(|e| format!("{arg}: {e}"))?
                }
                "--stall" => {
                    let stall = value()?;
                    let (method, ms) = stall.split_once('=').ok_or("--stall takes METHOD=MS")?;
                    let ms = ms.parse().map_err(|e| format!("--stall: {e}"))?;
                    script.stalls.insert(method.to_owned(), Duration::from_millis(ms));
                }
                "--hold" => {
                    let hold = value()?;
                    let (method, file) = hold.split_once('=').ok_or("--hold takes METHOD=FILE")?;
                    script.holds.insert(method.to_owned(), PathBuf::from(file));
                }
                "--answer" => {
                    let answer = value()?;
                    let (method, given) = answer
                        .split_once('=')
                        .ok_or("--answer takes METHOD=JSON or METHOD=FILE")?;
                    let result = match RawJson::parse(Bytes::copy_from_slice(given.as_bytes())) {
                        Ok(result) => result,
                        Err(_) => {
                            let bytes = std::fs::read(given).map_err(|e| format!("--answer {given}: {e}"))?;
                            RawJson::parse(bytes.into()).map_err(|e| format!("--answer {given}: {e}"))?
                        }
                    };
                    script.answers.insert(method.to_owned(), result);
                }
                "--capability" => {
                    let capability = value()?;
                    let (name, json) = capability.split_once('=').ok_or("--capability takes NAME=JSON")?;
                    let value =
                        serde_json::from_str(json).map_err(|e| format!("--capability {name}: {e}"))?;
                    script.capabilities.insert(name.to_owned(), value);
                }
                "--crash-after-initialize" => script.crash_on = Some("initialized".to_owned()),
                "--crash-on" => script.crash_on = Some(value()?),
                "--crash-after" => {
                    let ms = value()?.parse().map_err(|e| format!("--crash-after: {e}"))?;
                    script.crash_after = Some(Duration::from_millis(ms));
                }
                "--garbage-after" => {
                    let ms = value()?.parse().map_err(|e| format!("--garbage-after: {e}"))?;
                    script.garbage_after = Some(Duration::from_millis(ms));
                }
                "--ignore-cancel" => script.ignore_cancel = true,
                "--hang" => script.hang = true,
                "--log-requests" => script.log_requests = true,
                "--quiet" => script.quiet = true,
                "--semantic-tokens" => {
                    script.capabilities.insert("semanticTokensProvider".to_owned(), json!({
                        "legend": {"tokenTypes":["variable", "function"], "tokenModifiers":["readonly", "declaration"]},
                        "full": {"delta":true}, "range": true
                    }));
                }
                "--stderr" => script.stderr = Some(value()?),
                "--inactive" => {
                    let lines = value()?;
                    let (first, last) = lines.split_once('-').ok_or("--inactive takes FIRST-LAST")?;
                    let line = |n: &str| n.parse().map_err(|e| format!("--inactive: {e}"));
                    script.inactive.push((line(first)?, line(last)?));
                }
                other => return Err(format!("unknown argument {other}")),
            }
        }
        // An explicit capability overrides the shorthand used to build the initialize reply.
        if let Some(value) = script.capabilities.get("textDocumentSync")
            && let Ok(sync) = serde_json::from_value(value.clone())
        {
            script.sync = match sync {
                TextDocumentSyncCapability::Kind(kind) => kind,
                TextDocumentSyncCapability::Options(options) => {
                    options.change.unwrap_or(TextDocumentSyncKind::NONE)
                }
            };
        }
        Ok(script)
    }
}

#[derive(Debug, Default, serde::Serialize)]
struct Stats {
    progress: usize,
    progress_finished: bool,
    opened: usize,
    changed: usize,
    incremental_changes: usize,
    full_changes: usize,
    last_version: i32,
    closed: usize,
    saved: usize,
    saved_text: Option<String>,
    /// How many `didChange`s came before the last `didSave`.
    changed_when_saved: usize,
    sleeps: usize,
    cancelled: usize,
    delayed_success: usize,
    notified: BTreeMap<String, usize>,
    /// Exclude `ned-test/` requests so polling the stats cannot change the counts.
    requested: BTreeMap<String, usize>,
}

#[derive(Debug, Default)]
struct State {
    encoding: PositionEncoding,
    documents: HashMap<String, String>,
    /// Last full or delta result per open document.
    tokens: HashMap<String, (u64, Vec<u32>)>,
    answers: Vec<Value>,
    /// `open` and `changed` capture document state when the request arrived.
    requests: Vec<Value>,
    client_capabilities: Value,
    stats: Stats,
    progress_started: bool,
    /// A continuous flood has no final count until the client asks it to finish.
    progress_target: Option<usize>,
    shutdown: bool,
}

struct Fake {
    script: Script,
    state: Mutex<State>,
    initialized: OnceLock<Instant>,
    resume_progress: tokio::sync::Notify,
    progress_resumed: tokio::sync::Notify,
}

enum Answer {
    Now(Reply),
    After(Duration, Reply),
}

impl Fake {
    /// `--ignore-cancel` counts cancellations but preserves the delayed reply.
    fn request(
        &'static self,
        peer: &Peer,
        request: &Request,
        cancel: CancelToken,
    ) -> BoxFuture<'static, Reply> {
        self.crash_if_scripted(&request.method);
        if request.method == "initialize" {
            self.initialized.get_or_init(Instant::now);
        }
        if self.script.log_requests {
            self.log(request);
        }
        match request.method.as_str() {
            "shutdown" if self.script.hang => return future::pending().boxed(),
            "workspace/executeCommand" => {
                if let Ok(params) = request.params::<ExecuteCommandParams>()
                    && params.command == "ned-test/ask"
                    && let Some(arg) = params.arguments.into_iter().next()
                {
                    return ask(peer.clone(), Ok(arg)).boxed();
                }
            }
            "ned-test/ask" => return ask(peer.clone(), request.params()).boxed(),
            "ned-test/publish" => return publish(peer.clone(), request.params()).boxed(),
            "ned-test/notify" => return notify(peer.clone(), request.params()).boxed(),
            "ned-test/progress" => return progress(peer.clone(), request.params()).boxed(),
            "ned-test/startProgress" => return future::ready(self.start_progress(peer)).boxed(),
            "ned-test/finishProgress" => {
                #[derive(serde::Deserialize)]
                struct Finish {
                    minimum: usize,
                }
                let reply = request.params::<Finish>().and_then(|finish| {
                    let mut state = self.state.lock();
                    let target = finish.minimum.max(state.stats.progress + 1);
                    state.progress_target = Some(target);
                    encode(&target)
                });
                return future::ready(reply).boxed();
            }
            "ned-test/resumeProgress" => {
                return async move {
                    self.resume_progress.notify_one();
                    self.progress_resumed.notified().await;
                    encode(&self.state.lock().stats.progress)
                }
                .boxed();
            }
            _ => {}
        }
        let stall = self
            .script
            .stalls
            .get(&request.method)
            .copied()
            .unwrap_or_default();
        let (delay, reply) = match self.answer(request) {
            Answer::Now(reply) => (stall, reply),
            Answer::After(delay, reply) => (stall + delay, reply),
        };
        let hold = self.script.holds.get(&request.method);
        if delay.is_zero() && hold.is_none() {
            return future::ready(reply).boxed();
        }
        async move {
            let due = async {
                tokio::time::sleep(delay).await;
                while hold.is_some_and(|file| !file.exists()) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::select! {
                () = due => {
                    if reply.is_ok() {
                        self.state.lock().stats.delayed_success += 1;
                    }
                    reply
                },
                () = cancel.cancelled() => {
                    self.state.lock().stats.cancelled += 1;
                    Err(RpcError::new(ErrorKind::Cancelled, "the client cancelled it"))
                }
            }
        }
        .boxed()
    }

    fn start_progress(&'static self, peer: &Peer) -> Reply {
        let mut state = self.state.lock();
        if state.progress_started {
            return Err(RpcError::new(ErrorKind::Busy, "progress already started"));
        }
        state.progress_started = true;
        if !self.script.progress_flood.is_empty() {
            state.progress_target = Some(self.script.progress_flood.iter().sum());
        }
        drop(state);
        tokio::spawn(progress_flood(peer.clone(), self));
        Ok(RawJson::null())
    }

    fn log(&self, request: &Request) {
        if request.method.starts_with("ned-test/") {
            return;
        }
        let params = request.params::<Value>().unwrap_or(Value::Null);
        let mut state = self.state.lock();
        *state.stats.requested.entry(request.method.clone()).or_default() += 1;
        let open = params["textDocument"]["uri"]
            .as_str()
            .map(|uri| state.documents.contains_key(uri));
        let changed = state.stats.changed;
        state
            .requests
            .push(json!({"method": request.method, "params": params, "open": open, "changed": changed}));
    }

    fn crash_if_scripted(&self, method: &str) {
        if self.script.crash_on.as_deref() == Some(method) {
            eprintln!("ned-test-lsp: crashing on {method}");
            std::process::exit(CRASH);
        }
    }

    fn answer(&self, request: &Request) -> Answer {
        if let Some(result) = self.script.answers.get(request.method.as_str()) {
            return Answer::Now(Ok(result.clone()));
        }
        let reply = match request.method.as_str() {
            "initialize" => request.params().and_then(|params| self.initialize(params)),
            "shutdown" => {
                self.state.lock().shutdown = true;
                Ok(RawJson::null())
            }
            "textDocument/completion" => encode(&self.completion()),
            "textDocument/hover" => encode(&json!({"contents": "ned-test hover"})),
            "textDocument/inlayHint" | "textDocument/codeLens" => encode(&json!([])),
            "textDocument/semanticTokens/full"
            | "textDocument/semanticTokens/full/delta"
            | "textDocument/semanticTokens/range" => request.params().and_then(|p| self.semantic_tokens(p)),
            "workspace/executeCommand" => Ok(RawJson::null()),
            "codeLens/resolve" => request.params::<Value>().and_then(|lens| encode(&resolved(lens))),
            "ned-test/documentText" => request.params::<Value>().and_then(|params| {
                let uri = params["uri"].as_str().unwrap_or_default();
                let state = self.state.lock();
                encode(&state.documents.get(uri))
            }),
            "ned-test/largeError" => Err(RpcError {
                code: -32603,
                message: "界".repeat(1_000_000),
                data: Some(json!(vec![1; 500_000])),
            }),
            "ned-test/answers" => encode(&self.state.lock().answers),
            "ned-test/requests" => encode(&self.state.lock().requests),
            "ned-test/stats" => encode(&self.state.lock().stats),
            "ned-test/encoding" => encode(self.state.lock().encoding.kind().as_str()),
            "ned-test/clientCapabilities" => encode(&self.state.lock().client_capabilities),
            "ned-test/env" => request
                .params::<String>()
                .and_then(|name| encode(&std::env::var(name).ok())),
            "ned-test/sleep" => {
                self.state.lock().stats.sleeps += 1;
                return match request.params::<Value>() {
                    Ok(params) => {
                        let ms = params["ms"].as_u64().unwrap_or(0);
                        Answer::After(Duration::from_millis(ms), encode(&ms))
                    }
                    Err(error) => Answer::Now(Err(error)),
                };
            }
            "ned-test/exit" => {
                let code = request
                    .params::<Value>()
                    .ok()
                    .and_then(|params| params["code"].as_i64())
                    .unwrap_or(0);
                std::process::exit(i32::try_from(code).unwrap_or(CRASH));
            }
            method => Err(RpcError::method_not_found(method)),
        };
        Answer::Now(reply)
    }

    fn initialize(&self, params: InitializeParams) -> Reply {
        let told = serde_json::to_value(&params.capabilities)
            .map_err(|e| RpcError::new(ErrorKind::Internal, e.to_string()))?;
        self.state.lock().client_capabilities = told;
        let offered: Vec<PositionEncodingKind> = params
            .capabilities
            .general
            .and_then(|general| general.position_encodings)
            .unwrap_or_default();
        let (encoding, named) = match self.script.encoding {
            Encoding::Only16 => (PositionEncoding::Utf16, None),
            Encoding::Forced(encoding) => (encoding, Some(encoding.kind())),
            Encoding::Negotiate => {
                let encoding = offered
                    .iter()
                    .find_map(PositionEncoding::from_kind)
                    .unwrap_or(PositionEncoding::Utf16);
                (encoding, Some(encoding.kind()))
            }
        };
        self.state.lock().encoding = encoding;
        let mut result = serde_json::to_value(InitializeResult {
            capabilities: ServerCapabilities {
                position_encoding: named,
                text_document_sync: Some(TextDocumentSyncCapability::Kind(self.script.sync)),
                completion_provider: Some(CompletionOptions::default()),
                hover_provider: Some(true.into()),
                ..ServerCapabilities::default()
            },
            server_info: Some(ServerInfo {
                name: "ned-test-lsp".to_owned(),
                version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            }),
        })
        .map_err(|e| RpcError::new(ErrorKind::Internal, e.to_string()))?;
        if let Some(capabilities) = result["capabilities"].as_object_mut() {
            capabilities.extend(self.script.capabilities.clone());
        }
        encode(&result)
    }

    fn completion(&self) -> CompletionList {
        let edit_range = LspRange::new(Position::new(10, 4), Position::new(10, 7));
        let items = (0..self.script.items)
            .map(|i| CompletionItem {
                label: format!("candidate_{i}"),
                kind: Some(CompletionItemKind::FUNCTION),
                detail: Some("fn(&mut self, s: &str) -> Result<(), Error>".to_owned()),
                documentation: Some(Documentation::MarkupContent(MarkupContent {
                    kind: MarkupKind::Markdown,
                    value: "Inserts text at point.\n\n```rust\nbuf.insert(\"x\")\n```".to_owned(),
                })),
                sort_text: Some(format!("{i:08}")),
                text_edit: Some(TextEdit::new(edit_range, format!("candidate_{i}")).into()),
                ..CompletionItem::default()
            })
            .collect();
        CompletionList {
            is_incomplete: false,
            items,
        }
    }

    fn semantic_tokens(&self, params: Value) -> Reply {
        let uri = params["textDocument"]["uri"].as_str().unwrap_or_default();
        let mut state = self.state.lock();
        let Some(source) = state.documents.get(uri) else {
            return Err(RpcError::new(ErrorKind::InvalidArgument, "document not open"));
        };
        let text = Text::from(source.as_str());
        let range = serde_json::from_value::<LspRange>(params["range"].clone()).ok();
        let bytes = range.map_or(0..text.len(), |r| state.encoding.byte_range(&text, r));
        let mut walker = PositionWalker::new(&text, state.encoding);
        let mut data = Vec::new();
        let mut last = Position::default();
        let mut word = None;
        for (i, c) in source[bytes.clone()].char_indices().chain([(bytes.len(), ' ')]) {
            let end = bytes.start + i;
            if c == '_' || c.is_alphanumeric() {
                word.get_or_insert(end);
                continue;
            }
            let Some(start) = word.take() else { continue };
            if c != '(' && !source[..start].ends_with("void ") {
                continue;
            }
            let p = walker.position(start);
            let column = if p.line == last.line {
                p.character - last.character
            } else {
                p.character
            };
            data.extend([
                p.line - last.line,
                column,
                walker.position(end).character - p.character,
                1,
                2,
            ]);
            last = p;
        }
        if range.is_some() {
            return encode(&json!({"data": data}));
        }
        let (id, old) = state.tokens.entry(uri.to_owned()).or_default();
        let previous = params["previousResultId"]
            .as_str()
            .and_then(|s| s.parse::<u64>().ok());
        let delta = *id != 0 && previous == Some(*id);
        *id += 1;
        let result_id = id.to_string();
        let reply = if delta {
            let same = old.iter().zip(&data).take_while(|(a, b)| a == b).count();
            encode(&json!({"resultId": result_id, "edits": [{
                "start": same, "deleteCount": old.len() - same, "data": &data[same..]
            }]}))
        } else {
            encode(&json!({"resultId": result_id, "data": data}))
        };
        *old = data;
        reply
    }

    fn told(&'static self, peer: &Peer, notification: &Notification) {
        self.crash_if_scripted(&notification.method);
        *self
            .state
            .lock()
            .stats
            .notified
            .entry(notification.method.clone())
            .or_default() += 1;
        match notification.method.as_str() {
            "$/cancelRequest" => self.state.lock().stats.cancelled += 1,
            "initialized" => {
                if !self.script.quiet {
                    tokio::spawn(ask_what_servers_ask(peer.clone(), self));
                }
                if let [count] = self.script.progress_flood.as_slice()
                    && *count > 0
                {
                    let _ = self.start_progress(peer);
                }
            }
            "exit" if !self.script.hang => {
                let code = if self.state.lock().shutdown { 0 } else { 1 };
                std::process::exit(code);
            }
            "textDocument/didOpen" => {
                if let Ok(params) = notification.params::<DidOpenTextDocumentParams>() {
                    let uri = params.text_document.uri.as_str().to_owned();
                    let version = params.text_document.version;
                    let mut state = self.state.lock();
                    state.stats.opened += 1;
                    state.documents.insert(uri.clone(), params.text_document.text);
                    drop(state);
                    self.report_inactive(peer, &uri);
                    if !self.script.quiet {
                        tokio::spawn(publish_diagnostics(peer.clone(), uri, version));
                    }
                }
            }
            "textDocument/didChange" => {
                if let Ok(params) = notification.params::<DidChangeTextDocumentParams>() {
                    let uri = params.text_document.uri.as_str().to_owned();
                    self.changed(params);
                    self.report_inactive(peer, &uri);
                }
            }
            "textDocument/didClose" => {
                if let Ok(params) = notification.params::<DidCloseTextDocumentParams>() {
                    let mut state = self.state.lock();
                    state.documents.remove(params.text_document.uri.as_str());
                    state.tokens.remove(params.text_document.uri.as_str());
                    state.stats.closed += 1;
                }
            }
            "textDocument/didSave" => {
                let mut state = self.state.lock();
                state.stats.saved += 1;
                state.stats.changed_when_saved = state.stats.changed;
                if let Ok(params) = notification.params::<lsp_types::DidSaveTextDocumentParams>() {
                    if self.script.sync == TextDocumentSyncKind::NONE
                        && let Some(text) = &params.text
                        && let Some(document) = state.documents.get_mut(params.text_document.uri.as_str())
                    {
                        document.clone_from(text);
                    }
                    state.stats.saved_text = params.text;
                }
            }
            _ => {}
        }
    }

    fn report_inactive(&self, peer: &Peer, uri: &str) {
        if self.script.inactive.is_empty() || self.script.quiet {
            return;
        }
        let state = self.state.lock();
        let Some(document) = state.documents.get(uri) else {
            return;
        };
        let text = Text::from(document.as_str());
        let regions: Vec<_> = self
            .script
            .inactive
            .iter()
            .map(|&(first, last)| {
                let lines = text.line_range(first).start..text.line_range(last).end;
                state.encoding.range(&text, lines)
            })
            .collect();
        // clangd names no version: the regions are of the text it was sent last.
        let params = json!({"textDocument": {"uri": uri}, "regions": regions});
        let peer = peer.clone();
        tokio::spawn(async move {
            let _ = peer.notify("textDocument/inactiveRegions", &params).await;
        });
    }

    fn changed(&self, params: DidChangeTextDocumentParams) {
        let mut state = self.state.lock();
        let encoding = state.encoding;
        state.stats.changed += 1;
        state.stats.last_version = params.text_document.version;
        for change in &params.content_changes {
            if change.range.is_some() {
                state.stats.incremental_changes += 1;
            } else {
                state.stats.full_changes += 1;
            }
        }
        if self.script.sync == TextDocumentSyncKind::INCREMENTAL
            && params.content_changes.iter().any(|change| change.range.is_none())
        {
            return;
        }
        if let Some(text) = state.documents.get_mut(params.text_document.uri.as_str()) {
            apply_changes(text, &params.content_changes, encoding);
        }
    }
}

async fn progress_flood(peer: Peer, fake: &'static Fake) {
    let counts = &fake.script.progress_flood;
    let mut groups = counts.iter().copied().peekable();
    let mut pause_at = groups.next();
    let step = |value: Value| json!({"token":"index", "value":value});
    let begin = step(json!({"kind":"begin", "title":"Indexing"}));
    let _ = peer.notify("$/progress", &begin).await;
    // Sustained bursts leave room on the wire for statistics and diagnostic replies.
    let mut bursts = tokio::time::interval(Duration::from_millis(5));
    bursts.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    for i in 0_usize.. {
        let resumed = pause_at == Some(i) && groups.peek().is_some();
        if resumed {
            fake.resume_progress.notified().await;
            pause_at = groups.next().map(|count| i + count);
        }
        if i.is_multiple_of(256) {
            bursts.tick().await;
        }
        let report = step(json!({"kind":"report", "message":i.to_string()}));
        if peer.notify("$/progress", &report).await.is_err() {
            return;
        }
        let mut state = fake.state.lock();
        state.stats.progress += 1;
        if resumed {
            fake.progress_resumed.notify_one();
        }
        if Some(state.stats.progress) == state.progress_target {
            break;
        }
    }
    if peer
        .notify("$/progress", &step(json!({"kind":"end"})))
        .await
        .is_ok()
    {
        fake.state.lock().stats.progress_finished = true;
    }
}

fn flood_stderr(rate: usize) {
    let mut stderr = std::io::stderr();
    let mut buffer = vec![b'x'; rate.div_ceil(10).min(65536)];
    if let Some(last) = buffer.last_mut() {
        *last = b'\n';
    }
    loop {
        for step in 0..10 {
            let mut bytes = rate / 10 + usize::from(step < rate % 10);
            while bytes > 0 {
                let take = bytes.min(buffer.len());
                if stderr.write_all(&buffer[..take]).is_err() {
                    return;
                }
                bytes -= take;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

async fn ask_what_servers_ask(peer: Peer, fake: &'static Fake) {
    let never = CancelToken::never();
    let requests = [
        (
            "workspace/configuration",
            json!({"items": [{"section": "ned-test"}, {"section": "ned-test.nested"}]}),
        ),
        ("window/workDoneProgress/create", json!({"token": "ned-test-1"})),
        (
            "client/registerCapability",
            json!({"registrations": [{
                "id": "watch-1",
                "method": "workspace/didChangeWatchedFiles",
                "registerOptions": {"watchers": [{"globPattern": "**/*.rs"}]},
            }]}),
        ),
        ("workspace/workspaceFolders", Value::Null),
    ];
    for (method, params) in requests {
        let answer = match peer.request::<Value, Value>(method, &params, &never).await {
            Ok(result) => json!({"method": method, "result": result}),
            Err(error) => json!({"method": method, "error": error.to_string()}),
        };
        fake.state.lock().answers.push(answer);
    }
    let progress = |value: Value| json!({"token": "ned-test-1", "value": value});
    let steps = [
        progress(json!({"kind": "begin", "title": "Indexing", "percentage": 0})),
        progress(json!({"kind": "report", "message": "1/2", "percentage": 50})),
        progress(json!({"kind": "end", "message": "done"})),
    ];
    for step in steps {
        let _ = peer.notify("$/progress", &step).await;
    }
    let message = json!({"type": 3, "message": "ned-test-lsp is ready"});
    let _ = peer.notify("window/logMessage", &message).await;
    let _ = peer.notify("window/showMessage", &message).await;
}

fn resolved(mut lens: Value) -> Value {
    if let Some(title) = lens["data"]["title"].as_str() {
        let command = lens["data"]["command"].as_str().unwrap_or("ned-test.lens");
        let arguments = lens["data"]["arguments"].clone();
        lens["command"] = json!({"title": title, "command": command, "arguments": arguments});
    }
    lens
}

async fn publish(peer: Peer, params: Result<Value, RpcError>) -> Reply {
    let mut params = params?;
    // Expand on the server so a stress fixture never builds thousands of Lua tables on the core.
    if let Some(count) = params["copies"].as_u64()
        && let Some(items) = params["diagnostics"].as_array_mut()
        && let Some(first) = items.first().cloned()
    {
        items.resize(usize::try_from(count).unwrap_or_default(), first);
        for (line, item) in items.iter_mut().enumerate() {
            item["range"]["start"]["line"] = json!(line);
            item["range"]["end"]["line"] = json!(line);
            item["data"] = json!({"line": line});
        }
        // The earliest displayed diagnostics are the last exact matches on the wire.
        items.reverse();
    }
    let _ = peer.notify("textDocument/publishDiagnostics", &params).await;
    Ok(RawJson::null())
}

async fn progress(peer: Peer, params: Result<Value, RpcError>) -> Reply {
    let mut params = params?;
    if let Some(count) = params
        .as_object_mut()
        .and_then(|p| p.remove("count"))
        .and_then(|v| v.as_u64())
    {
        for i in 0..count {
            params["token"] = json!(i);
            if peer.notify("$/progress", &params).await.is_err() {
                break;
            }
        }
    } else {
        let _ = peer.notify("$/progress", &params).await;
    }
    Ok(RawJson::null())
}

async fn notify(peer: Peer, params: Result<Value, RpcError>) -> Reply {
    let params = params?;
    let method = params["method"].as_str().unwrap_or_default();
    peer.notify(method, &params["params"])
        .await
        .map_err(|error| RpcError::new(ErrorKind::Internal, error.to_string()))?;
    Ok(RawJson::null())
}

async fn ask(peer: Peer, params: Result<Value, RpcError>) -> Reply {
    let params = params?;
    let method = params["method"].as_str().unwrap_or_default();
    let never = CancelToken::never();
    let answer = match peer
        .request::<Value, Value>(method, &params["params"], &never)
        .await
    {
        Ok(result) => json!({"result": result}),
        Err(PeerError::Remote(error)) => json!({"error": error}),
        Err(error) => json!({"error": {"message": error.to_string()}}),
    };
    encode(&answer)
}

async fn publish_diagnostics(peer: Peer, uri: String, version: i32) {
    let diagnostic = Diagnostic::new_simple(
        LspRange::new(Position::new(0, 0), Position::new(0, 1)),
        "ned-test diagnostic".to_owned(),
    );
    let params = json!({"uri": uri, "version": version, "diagnostics": [diagnostic]});
    let _ = peer.notify("textDocument/publishDiagnostics", &params).await;
}

fn encode<T: serde::Serialize + ?Sized>(value: &T) -> Reply {
    RawJson::encode(value).map_err(RpcError::internal)
}

fn stdin_chunks(fake: &'static Fake) -> impl Stream<Item = Bytes> + Send + Unpin {
    let (chunks, mut received) = mpsc::channel(16);
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buffer = vec![0; 64 << 10];
        while let Ok(n) = stdin.read(&mut buffer) {
            if let (Some(after), Some(start)) = (fake.script.stop_reading_after, fake.initialized.get())
                && start.elapsed() >= after
            {
                // Keep both the descriptor and sender alive, so the peer never observes EOF.
                loop {
                    std::thread::park();
                }
            }
            if n == 0
                || chunks
                    .blocking_send(Bytes::copy_from_slice(&buffer[..n]))
                    .is_err()
            {
                break;
            }
        }
    });
    stream::poll_fn(move |cx| received.poll_recv(cx))
}

struct StdoutWriter {
    chunks: mpsc::Sender<Vec<u8>>,
    buffer: Vec<u8>,
}

const GARBAGE: &[u8] = b"this is not a header\r\n\r\n";

impl StdoutWriter {
    fn start() -> Self {
        let (chunks, mut received) = mpsc::channel::<Vec<u8>>(16);
        std::thread::spawn(move || {
            let mut stdout = std::io::stdout().lock();
            while let Some(chunk) = received.blocking_recv() {
                if stdout.write_all(&chunk).and_then(|()| stdout.flush()).is_err() {
                    break;
                }
            }
        });
        Self {
            chunks,
            buffer: Vec::new(),
        }
    }
}

impl FrameWrite for StdoutWriter {
    async fn write_frame(&mut self, frame: &Frame) -> Result<(), FrameError> {
        self.buffer.extend_from_slice(Header::new(frame.len()).as_bytes());
        for part in frame.parts() {
            self.buffer.extend_from_slice(part);
        }
        Ok(())
    }

    async fn flush(&mut self) -> Result<(), FrameError> {
        let chunk = std::mem::take(&mut self.buffer);
        self.chunks
            .send(chunk)
            .await
            .map_err(|_| FrameError::Io(std::io::ErrorKind::BrokenPipe.into()))
    }

    async fn shutdown(&mut self) -> Result<(), FrameError> {
        self.flush().await
    }
}

fn main() -> ExitCode {
    let script = match Script::parse(std::env::args().skip(1)) {
        Ok(script) => script,
        Err(error) => {
            eprintln!("ned-test-lsp: {error}");
            return ExitCode::from(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("ned-test-lsp: no runtime: {error}");
            return ExitCode::from(2);
        }
    };
    if let Some(text) = &script.stderr {
        eprintln!("{text}");
    }
    let fake: &'static Fake = Box::leak(Box::new(Fake {
        script,
        state: Mutex::default(),
        initialized: OnceLock::new(),
        resume_progress: tokio::sync::Notify::new(),
        progress_resumed: tokio::sync::Notify::new(),
    }));
    runtime.block_on(serve(fake))
}

/// Exit code 1 on `exit` or EOF means the default `shutdown` handler never ran.
async fn serve(fake: &'static Fake) -> ExitCode {
    if let Some(after) = fake.script.crash_after {
        tokio::spawn(async move {
            tokio::time::sleep(after).await;
            eprintln!("ned-test-lsp: crashing after {after:?}");
            std::process::exit(CRASH);
        });
    }
    let limits = Limits::LSP;
    if fake.script.stderr_flood > 0 {
        std::thread::spawn(|| flood_stderr(fake.script.stderr_flood));
    }
    let reader = decode_chunks(stdin_chunks(fake), ContentLengthDecoder::new(limits.max_message));
    // Route cancellation to the notification handler instead of dropping the request future.
    let mut dialect = Dialect::LSP;
    if fake.script.ignore_cancel {
        dialect.cancel_method = "ned-test/unused";
    }
    let config = PeerConfig::new("ned-test-lsp", dialect, limits);
    let writer = StdoutWriter::start();
    if let Some(after) = fake.script.garbage_after {
        let raw = writer.chunks.clone();
        tokio::spawn(async move {
            tokio::time::sleep(after).await;
            eprintln!("ned-test-lsp: writing garbage after {after:?}");
            let _ = raw.send(GARBAGE.to_vec()).await;
        });
    }
    let peer = Peer::start(
        &tokio::runtime::Handle::current(),
        config,
        reader.boxed(),
        writer,
        Forward(fake),
    );
    peer.closed().await;
    if fake.script.hang {
        future::pending::<()>().await;
    }
    ExitCode::from(if fake.state.lock().shutdown { 0 } else { 1 })
}

struct Forward(&'static Fake);

impl Incoming for Forward {
    fn request(&self, peer: &Peer, request: Request, cancel: CancelToken) -> BoxFuture<'static, Reply> {
        self.0.request(peer, &request, cancel)
    }

    fn notification(&self, peer: &Peer, notification: Notification) -> BoxFuture<'static, ()> {
        self.0.told(peer, &notification);
        Box::pin(future::ready(()))
    }
}
