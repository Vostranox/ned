// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! LSP scenarios run `ned-test-lsp` as a real child process. Server waits use wall time.
//! Server numbers belong to one harness on one thread.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::{CancelToken, Version};
use ned_core::value::Value;
use ned_lsp::{
    ClientDelegate, DocSync, LspConfig, LspService, RawJson, ServerEvent, ServerHandle, ServerSpec,
    ServerStatus, SyncBatch, Uri,
};
use ned_proc::Jobs;
use ned_text::{ChangeSet, Text};
use parking_lot::Mutex;

use super::map;
use crate::assemble::{ServiceContext, ServiceOverrides};
use crate::headless::harness::{Harness, call_limit};

thread_local! {
    static STARTED: RefCell<Option<Started>> = const { RefCell::new(None) };
}

struct Started {
    fixture: PathBuf,
    lsp: LspService,
    told: Arc<Told>,
    servers: Vec<Server>,
}

struct Server {
    handle: ServerHandle,
    documents: HashMap<String, Document>,
    told: Arc<Told>,
}

struct Document {
    uri: Uri,
    /// The buffer's version and text the server has.
    version: Version,
    text: Text,
    /// The document's version in the protocol.
    sent: i32,
    sync: DocSync,
}

pub fn services() -> ServiceOverrides {
    ServiceOverrides {
        jobs: Some(Arc::new(|cx: &ServiceContext<'_>| {
            Jobs::start(cx.rt.clone(), Arc::clone(cx.env)).unwrap_or_else(|err| {
                tracing::warn!(target: "ned_app", %err, "the lsp scenarios run without processes");
                Jobs::null()
            })
        })),
        ..ServiceOverrides::default()
    }
}

pub fn call(h: &mut Harness, call: &str, args: Vec<Value>) -> Result<Value, String> {
    match call {
        "fill_writer" => {
            let server = attached(h)?;
            let uri = h
                .core()
                .read(|r| {
                    let ed = r.editor();
                    let view = ned_core::list::target::selected_window(ed)?;
                    let file = ed.buffers.get(ed.views.get(view)?.buffer)?.file.as_ref()?;
                    Uri::from_file_path(&file.path).ok()
                })
                .map_err(|err| err.to_string())?
                .filter(|uri| server.is_open(uri))
                .ok_or("the selected document is not open on the server")?;
            let text = Text::from("x".repeat(64 * 1024).as_str());
            // Each large notification has a separate header and body in the job input queue.
            for _ in 0..=ned_platform::pty::INPUT_QUEUE / 2 {
                server.did_save(&uri, Some(text.clone()));
            }
            Ok(Value::Nil)
        }
        "writer_full" => {
            let server = attached(h)?;
            Ok(Value::Bool(
                server
                    .log_since(0)
                    .iter()
                    .any(|entry| entry.text == "server input queue full"),
            ))
        }
        "wall_ms" => {
            static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
            Ok(millis(START.get_or_init(Instant::now).elapsed()))
        }
        "reset_worst" => {
            h.core().stalls().reset_worst();
            Ok(Value::Nil)
        }
        // Measuring the first visible edit requires screen recording and the manual clock.
        "edit_ms" => {
            let typed = args.first().and_then(Value::as_str).ok_or("missing input")?;
            let visible = args
                .get(1)
                .and_then(Value::as_str)
                .ok_or("missing expected edit")?;
            h.edit_latency(typed, visible)
                .map(millis)
                .ok_or_else(|| format!("edit never painted: {}", h.screen()))
        }
        "exit" => exit(h),
        "server" => server_path().map(|path| Value::from(path.to_string_lossy().as_ref())),
        "start" => start(h, &args),
        "status" => with_server(h, &args, |_, server, _| Ok(status(&server.handle.status()))),
        "open" => with_server(h, &args, open),
        "sync" => with_server(h, &args, sync),
        "text" => with_server(h, &args, served),
        "request" if args.first().and_then(Value::as_str) == Some("attached") => {
            // Query the attached server without first running the core to quiet.
            request(h, &attached(h)?, &args[1..])
        }
        "request" => with_server(h, &args, |h, server, rest| request(h, &server.handle, rest)),
        "events" => with_server(h, &args, |_, server, _| {
            Ok(server.told.counts(server.handle.id()).value())
        }),
        "log" => with_server(h, &args, |_, server, _| {
            let entries = server.handle.log_since(0);
            let lines = entries
                .iter()
                .map(|entry| Value::from(format!("{} {}", entry.kind.as_str(), entry.text).as_str()));
            Ok(Value::List(lines.collect()))
        }),
        "stop" => with_server(h, &args, |h, server, _| {
            server.handle.shutdown();
            let status = wait(h, server.handle.stopped())?;
            Ok(Value::from(format!("{:?}", status.phase).as_str()))
        }),
        _ => Err(super::unknown("lsp", call)),
    }
}

fn millis(duration: Duration) -> Value {
    Value::Int(i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
}

fn attached(h: &Harness) -> Result<ServerHandle, String> {
    h.core()
        .read(|r| {
            let ed = r.editor();
            let view = ned_core::list::target::selected_window(ed)?;
            ned_code::attach::server_for(ed, ed.views.get(view)?.buffer)
        })
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "no attached server".to_owned())
}

/// The server supervisor must stop within the editor's exit deadline.
fn exit(h: &mut Harness) -> Result<Value, String> {
    let server = attached(h)?;
    let start = std::time::Instant::now();
    let core = h.core();
    let keys = core
        .read(|r| ned_core::keymap::describe::KeyNames::focused(r, core).bound_key("editor.exit"))
        .map_err(|e| e.to_string())?
        .ok_or("editor.exit has no binding")?;
    h.keys(&keys);
    h.finish_exit()?;
    let left = crate::runtime::EXIT_DEADLINE.saturating_sub(start.elapsed());
    let ended = h
        .services_runtime()
        .block_on(async { tokio::time::timeout(left, server.stopped()).await })
        .map_err(|_| "server supervisor outlived exit")?;
    if start.elapsed() > crate::runtime::EXIT_DEADLINE {
        return Err("editor.exit exceeded its deadline".into());
    }
    Ok(status(&ended))
}

fn server_path() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("NED_TEST_LSP") {
        return Ok(PathBuf::from(path));
    }
    let exe = std::env::current_exe().map_err(|err| err.to_string())?;
    let name = format!("ned-test-lsp{}", std::env::consts::EXE_SUFFIX);
    // Cargo test binaries live in `deps/`, one directory below the server.
    exe.ancestors()
        .skip(1)
        .take(2)
        .map(|dir| dir.join(&name))
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| "ned-test-lsp is not built (cargo build -p ned-lsp --bin ned-test-lsp)".to_owned())
}

fn start(h: &mut Harness, args: &[Value]) -> Result<Value, String> {
    let args: Vec<&str> = args
        .iter()
        .map(|arg| arg.as_str().ok_or("start takes strings"))
        .collect::<Result<_, _>>()?;
    let spec = Arc::new(ServerSpec::new(server_path()?).with_args(args));
    let fixture = h.fixture().dir().to_path_buf();
    let handle = STARTED.with_borrow_mut(|started| {
        let started = started.get_or_insert_with(|| new_started(h, &fixture));
        if started.fixture != fixture {
            *started = new_started(h, &fixture);
        }
        started.lsp.ensure(spec, fixture)
    });
    wait(h, handle.ready(&CancelToken::never()))?.map_err(|err| err.to_string())?;
    let number = STARTED.with_borrow_mut(|started| {
        let started = started.as_mut()?;
        let told = Arc::clone(&started.told);
        started.servers.push(Server {
            handle,
            documents: HashMap::new(),
            told,
        });
        Some(started.servers.len())
    });
    let number = number.ok_or("the harness has no servers")?;
    Ok(Value::Int(i64::try_from(number).unwrap_or(i64::MAX)))
}

fn new_started(h: &Harness, fixture: &Path) -> Started {
    let services = h.core().services();
    let told = Arc::new(Told::default());
    let config = LspConfig::new(
        h.services_runtime().handle().clone(),
        services.jobs.clone(),
        services.cpu.clone(),
    )
    .with_delegate(Arc::clone(&told) as Arc<dyn ClientDelegate>);
    Started {
        fixture: fixture.to_path_buf(),
        lsp: LspService::new(config),
        told,
        servers: Vec::new(),
    }
}

fn with_server<T>(
    h: &mut Harness,
    args: &[Value],
    f: impl FnOnce(&mut Harness, &mut Server, &[Value]) -> Result<T, String>,
) -> Result<T, String> {
    let (number, rest) = args.split_first().ok_or("the call takes a server number")?;
    let index = number
        .as_int()
        .and_then(|n| usize::try_from(n).ok())
        .and_then(|n| n.checked_sub(1));
    let fixture = h.fixture().dir().to_path_buf();
    STARTED.with_borrow_mut(|started| {
        let server = started
            .as_mut()
            .filter(|started| started.fixture == fixture)
            .zip(index)
            .and_then(|(started, index)| started.servers.get_mut(index))
            .ok_or("no such server")?;
        f(h, server, rest)
    })
}

fn open(h: &mut Harness, server: &mut Server, args: &[Value]) -> Result<Value, String> {
    let name = args
        .first()
        .and_then(Value::as_str)
        .ok_or("open takes a buffer name")?;
    let language = args.get(1).and_then(Value::as_str).unwrap_or("plaintext");
    let (text, version, path) = read_buffer(h, name, |buffer| {
        let path = buffer.file.as_ref().map(|file| file.path.clone());
        (buffer.text().clone(), buffer.version(), path)
    })?;
    let path = path.unwrap_or_else(|| h.fixture().dir().join(name));
    let uri = Uri::from_file_path(&std::path::absolute(&path).map_err(|err| err.to_string())?)
        .map_err(|err| err.to_string())?;
    server.handle.did_open(uri.clone(), language, 1, text.clone());
    let document = Document {
        uri,
        version,
        text,
        sent: 1,
        sync: server.handle.doc_sync(),
    };
    server.documents.insert(name.to_owned(), document);
    Ok(Value::Nil)
}

fn sync(h: &mut Harness, server: &mut Server, args: &[Value]) -> Result<Value, String> {
    let name = args
        .first()
        .and_then(Value::as_str)
        .ok_or("sync takes a buffer name")?;
    let document = server.documents.get_mut(name).ok_or("the buffer is not open")?;
    let since = document.version;
    let (now, version, changes): (Text, Version, Option<ChangeSet>) = read_buffer(h, name, |buffer| {
        (
            buffer.text().clone(),
            buffer.version(),
            buffer.changes().since(since),
        )
    })?;
    if version == document.version {
        return Ok(Value::Nil);
    }
    let encoding = server.handle.encoding().ok_or("the server does not run")?;
    let batch = match changes {
        Some(changes) => {
            document.sync.record(&document.text, &changes, encoding);
            document.sync.take(&now)
        }
        None => Some(SyncBatch::Full(now.clone())),
    };
    let Some(batch) = batch else {
        return Ok(Value::Nil);
    };
    let kind = if batch.is_full() { "full" } else { "incremental" };
    document.sent += 1;
    server.handle.did_change(&document.uri, document.sent, batch);
    document.version = version;
    document.text = now;
    Ok(Value::from(kind))
}

fn served(h: &mut Harness, server: &mut Server, args: &[Value]) -> Result<Value, String> {
    let name = args
        .first()
        .and_then(Value::as_str)
        .ok_or("text takes a buffer name")?;
    let uri = &server.documents.get(name).ok_or("the buffer is not open")?.uri;
    let params = RawJson::encode(&serde_json::json!({ "uri": uri })).map_err(|err| err.to_string())?;
    let result = raw_request(h, &server.handle, "ned-test/documentText", Some(params))?;
    let text: Option<String> = result.decode().map_err(|err| err.to_string())?;
    Ok(text.as_deref().map_or(Value::Nil, Value::from))
}

fn request(h: &Harness, server: &ServerHandle, args: &[Value]) -> Result<Value, String> {
    let method = args
        .first()
        .and_then(Value::as_str)
        .ok_or("request takes a method")?;
    let params = match args.get(1).and_then(Value::as_str) {
        Some(json) => Some(RawJson::parse(json.to_owned().into()).map_err(|err| err.to_string())?),
        None => None,
    };
    let result = raw_request(h, server, method, params)?;
    Ok(Value::from(result.to_string().as_str()))
}

fn raw_request(
    h: &Harness,
    server: &ServerHandle,
    method: &str,
    params: Option<RawJson>,
) -> Result<RawJson, String> {
    let never = CancelToken::never();
    wait(h, server.request_raw(method, params, &never))?.map_err(|err| err.to_string())
}

fn read_buffer<T>(
    h: &Harness,
    name: &str,
    f: impl FnOnce(&ned_core::buffer::Buffer) -> T,
) -> Result<T, String> {
    h.core()
        .read(|r| {
            let editor = r.editor();
            let id = editor.buffers.by_name(name)?;
            editor.buffers.get(id).map(f)
        })
        .map_err(|err| err.to_string())?
        .ok_or_else(|| format!("no buffer named `{name}`"))
}

fn wait<F: Future>(h: &Harness, f: F) -> Result<F::Output, String> {
    let limit = call_limit();
    h.services_runtime()
        .block_on(async { tokio::time::timeout(limit, f).await })
        .map_err(|_| format!("the server did not answer within {limit:?}"))
}

fn status(status: &ServerStatus) -> Value {
    let mut fields = vec![
        ("phase", Value::from(format!("{:?}", status.phase).as_str())),
        (
            "generation",
            Value::Int(i64::try_from(status.generation).unwrap_or(i64::MAX)),
        ),
        ("restarts", Value::Int(i64::from(status.restarts))),
    ];
    if let Some(encoding) = status.encoding {
        fields.push(("encoding", Value::from(encoding.kind().as_str())));
    }
    if let Some(sync) = status.sync {
        fields.push(("sync", Value::from(format!("{sync:?}").as_str())));
    }
    if let Some(error) = &status.error {
        fields.push(("error", Value::from(error.to_string().as_str())));
    }
    map(fields)
}

#[derive(Default)]
struct Told(Mutex<HashMap<u64, Counts>>);

#[derive(Clone, Copy, Default)]
struct Counts {
    diagnostics: i64,
    progress: i64,
    messages: i64,
    logs: i64,
}

impl Counts {
    fn value(self) -> Value {
        map(vec![
            ("diagnostics", Value::Int(self.diagnostics)),
            ("progress", Value::Int(self.progress)),
            ("messages", Value::Int(self.messages)),
            ("logs", Value::Int(self.logs)),
        ])
    }
}

impl Told {
    fn counts(&self, server: u64) -> Counts {
        self.0.lock().get(&server).copied().unwrap_or_default()
    }
}

impl ClientDelegate for Told {
    fn event(&self, server: &ServerHandle, event: ServerEvent) {
        let mut told = self.0.lock();
        let counts = told.entry(server.id()).or_default();
        match event {
            ServerEvent::Diagnostics(_) => counts.diagnostics += 1,
            ServerEvent::Progress(_) => counts.progress += 1,
            ServerEvent::Message(_) => counts.messages += 1,
            ServerEvent::Log(_) => counts.logs += 1,
            _ => {}
        }
    }
}
