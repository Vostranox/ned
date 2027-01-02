// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Tests that need `ned-test-lsp` pass without running if the binary is missing.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::cell::RefCell;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures_util::future::BoxFuture;
use ned_app::headless::{Harness, HarnessOpts, ext};
use ned_base::{BufferId, CancelToken};
use ned_code::attach::server_for;
use ned_core::TaskScope;
use ned_core::prompt::choice::REST;
use ned_core::value::Value;
use ned_lsp::{RawJson, ServerPhase};
use ned_lua::Vm;
use ned_lua::unit::{self, UnitOptions};
use ned_platform::fs::{Bytes, DirEntry, FileKind, SaveRequest, SavedFile, Stat, Vfs};

const POPUP: &str = "completion-popup";

const LIMIT: Duration = Duration::from_secs(20);

const TEXT: &str = "fn main() {\n    let x = 1;\n}\n";

fn harness() -> Option<(Harness, String)> {
    let mut h = Harness::new(HarnessOpts {
        files: vec![
            ("src/main.rs".to_owned(), TEXT.to_owned()),
            ("src/lib.rs".to_owned(), "pub fn lib() {}\n".to_owned()),
        ],
        services: ext::services("lsp"),
        ..HarnessOpts::default()
    })
    .expect("a harness");
    match ext::call(&mut h, "lsp", "server", Vec::new()) {
        Ok(Value::Str(path)) => Some((h, path.to_string())),
        _ => {
            eprintln!("skipped: ned-test-lsp is not built (cargo build -p ned-lsp --bin ned-test-lsp)");
            None
        }
    }
}

#[derive(Default)]
struct Storage {
    hold: std::sync::atomic::AtomicBool,
    /// Holds the next rename after the move, or a creation or removal before it starts.
    hold_operation: std::sync::atomic::AtomicBool,
    /// Refuse `taken.rs` synchronously, without yielding to the pool.
    refuse_taken: std::sync::atomic::AtomicBool,
    /// Replace `closed.rs` just before reading it. An empty string deletes it.
    swap: parking_lot::Mutex<Option<&'static str>>,
    /// Simulate a case-insensitive volume only for the directory spelled `Old` or `old`.
    ignore_case: std::sync::atomic::AtomicBool,
    waiting: std::sync::atomic::AtomicBool,
    release: tokio::sync::Notify,
}

impl Storage {
    fn pause(&self) {
        self.hold.store(true, Ordering::SeqCst);
    }

    async fn gate(&self) {
        if self.hold.swap(false, Ordering::SeqCst) {
            self.held().await;
        }
    }

    async fn held(&self) {
        self.waiting.store(true, Ordering::SeqCst);
        self.release.notified().await;
    }

    fn stored(&self, p: &Path) -> PathBuf {
        if !self.ignore_case.load(Ordering::SeqCst) {
            return p.to_owned();
        }
        let parts = p.components();
        parts
            .map(|part| {
                if part.as_os_str() == "Old" {
                    "old".as_ref()
                } else {
                    part.as_os_str()
                }
            })
            .collect()
    }

    async fn operation(&self) {
        if self.hold_operation.swap(false, Ordering::SeqCst) {
            self.held().await;
        }
    }

    fn wait(&self, h: &mut Harness) {
        h.wait_for(|_| self.waiting.load(Ordering::SeqCst), LIMIT)
            .expect("reached storage");
        h.advance(Duration::from_millis(250));
    }
}

struct Observed(Arc<dyn Vfs>, Arc<Storage>);

/// The answer Windows gives for a name below a file: nothing is there.
fn as_windows<T>(answer: io::Result<T>) -> io::Result<T> {
    answer.map_err(|err| match err.kind() {
        io::ErrorKind::NotADirectory => io::ErrorKind::NotFound.into(),
        _ => err,
    })
}

impl Vfs for Observed {
    fn stat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
        self.0.stat(&self.1.stored(p))
    }

    fn stat_many_checked(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, io::Result<Vec<io::Result<Stat>>>> {
        let paths = paths.iter().map(|path| self.1.stored(path)).collect();
        self.0.stat_many_checked(paths)
    }

    fn read(&self, p: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
        self.0.read(p)
    }

    fn read_max(&self, p: &Path, limit: u64) -> BoxFuture<'_, io::Result<Bytes>> {
        if p.ends_with("closed.rs")
            && let Some(text) = self.1.swap.lock().take()
        {
            let (write, p) = (Bytes::from_static(text.as_bytes()), p.to_owned());
            return Box::pin(async move {
                if text.is_empty() {
                    self.0.remove_file(&p).await?;
                } else {
                    self.0.save(&p, write, &SaveRequest::default()).await?;
                }
                self.0.read_max(&p, limit).await
            });
        }
        self.0.read_max(&self.1.stored(p), limit)
    }

    fn canonicalize(&self, p: &Path) -> BoxFuture<'_, io::Result<PathBuf>> {
        let real = self.0.canonicalize(&self.1.stored(p));
        Box::pin(async move { as_windows(real.await) })
    }

    fn list_dir(&self, p: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
        self.0.list_dir(p)
    }

    fn create_dir_all(&self, p: &Path) -> BoxFuture<'_, io::Result<()>> {
        self.0.create_dir_all(p)
    }

    fn create_direct(&self, p: &Path, kind: FileKind) -> BoxFuture<'_, io::Result<()>> {
        if self.1.refuse_taken.load(Ordering::SeqCst) && p.ends_with("taken.rs") {
            return Box::pin(std::future::ready(Err(io::ErrorKind::AlreadyExists.into())));
        }
        let p = p.to_owned();
        Box::pin(async move {
            self.1.operation().await;
            self.0.create_direct(&p, kind).await
        })
    }

    fn rename_known(&self, from: &Path, to: &Path, known: &Stat) -> BoxFuture<'_, io::Result<()>> {
        let moved = self.0.rename_known(&self.1.stored(from), to, known);
        Box::pin(async move {
            moved.await?;
            self.1.operation().await;
            Ok(())
        })
    }

    fn remove_known(&self, p: &Path, known: &Stat) -> BoxFuture<'_, io::Result<()>> {
        let (p, known) = (p.to_owned(), known.clone());
        Box::pin(async move {
            self.1.operation().await;
            self.0.remove_known(&p, &known).await
        })
    }

    fn write_exclusive(&self, p: &Path, data: Bytes, mode: Option<u32>) -> BoxFuture<'_, io::Result<()>> {
        self.0.write_exclusive(p, data, mode)
    }

    fn lstat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
        let lstat = self.0.lstat(&self.1.stored(p));
        let waits = p.ends_with("main.rs");
        Box::pin(async move {
            if waits {
                self.1.gate().await;
            }
            as_windows(lstat.await)
        })
    }

    fn save(&self, p: &Path, data: Bytes, request: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
        let save = self.0.save(p, data, request);
        Box::pin(async move {
            self.1.gate().await;
            save.await
        })
    }
}

const OBSERVED: &str = "fn main() { other(); }\nfn other() {}\n";

fn observed_server() -> Option<(Harness, String, Arc<Storage>)> {
    let storage = Arc::<Storage>::default();
    let observe = Arc::clone(&storage);
    let mut services = ext::services("lsp");
    services.vfs = Some(Arc::new(move |vfs| Arc::new(Observed(vfs, Arc::clone(&observe)))));
    let mut h = Harness::new(HarnessOpts {
        files: vec![
            (".project".into(), String::new()),
            ("src/main.rs".into(), OBSERVED.into()),
            ("src/lib.rs".into(), "pub fn lib() {}\n".into()),
        ],
        services,
        ..HarnessOpts::default()
    })
    .expect("editor");
    match ext::call(&mut h, "lsp", "server", Vec::new()) {
        Ok(Value::Str(server)) => Some((h, server.to_string(), storage)),
        _ => {
            eprintln!("skipped: ned-test-lsp is not built");
            None
        }
    }
}

#[test]
fn definition_rechecks_an_already_open_file_after_a_missed_watch_event() {
    let Some((mut h, server, _)) = observed_server() else {
        return;
    };
    let uri = ned_lsp::Uri::from_file_path(&h.path("src/lib.rs")).expect("URI");
    let location = serde_json::json!({"uri":uri, "range":{
        "start":{"line":0, "character":7}, "end":{"line":0, "character":10}}});
    let answer = format!("textDocument/definition={location}");
    let b = attach(
        &mut h,
        &server,
        &[
            "--quiet",
            "--capability",
            "definitionProvider=true",
            "--answer",
            &answer,
        ],
    );
    h.wait_for(|h| phase(h, b) == Some(ServerPhase::Running), LIMIT)
        .expect("attached");
    h.keys("M-.");
    h.wait_for(|h| h.core().activity().gate_idle, LIMIT)
        .expect("jump");
    h.settle();
    assert_eq!(h.buffer("lib.rs"), "pub fn lib() {}\n");
    lua(&mut h, "ned.view.current():set_buffer(ned.buffer.get('main.rs'))");
    h.fixture()
        .write("src/lib.rs", "pub fn lib() { changed(); }\n")
        .expect("external edit");
    h.settle();
    assert_eq!(h.buffer("lib.rs"), "pub fn lib() {}\n");
    h.keys("M-.");
    h.wait_for(|h| h.core().activity().gate_idle, LIMIT)
        .expect("jump");
    h.settle();
    assert_eq!(h.buffer("lib.rs"), "pub fn lib() { changed(); }\n");
}

#[test]
fn a_resolved_action_s_edit_is_of_the_text_the_server_had_when_it_resolved() {
    let Some((mut h, server)) = harness() else { return };
    init_lua(&mut h, r#"ned.keymap.set("global", "<f5>", "lsp.code_actions")"#);
    let uri = ned_lsp::Uri::from_file_path(&h.path("src/main.rs")).unwrap();
    // Typing while the picker is open moves the target to line 2.
    let resolved = format!(
        r#"codeAction/resolve={{"title":"Rename","edit":{{"changes":{{"{uri}":[{{"range":{{"start":{{"line":2,"character":8}},"end":{{"line":2,"character":9}}}},"newText":"renamed"}}]}}}}}}"#
    );
    let main = attach(
        &mut h,
        &server,
        &[
            "--quiet",
            "--capability",
            "codeActionProvider=true",
            "--answer",
            r#"textDocument/codeAction=[{"title":"Rename","isPreferred":true,"data":1},{"title":"Other","data":2}]"#,
            "--answer",
            &resolved,
        ],
    );
    h.wait_for(|h| phase(h, main) == Some(ServerPhase::Running), LIMIT)
        .expect("attached");
    h.keys("<f5>");
    h.wait_for(|h| h.screen().contains("default Rename"), LIMIT)
        .unwrap_or_else(|_| panic!("{}", h.screen()));
    h.update(|cx| cx.edit(main).unwrap().replace(0..0, "// top\n").unwrap());
    h.advance(Duration::from_millis(600));
    h.settle();
    run_until(&mut h, "the change", |h| stat(h, main, "changed") == 1);
    h.keys("RET");
    h.wait_for(|h| h.core().activity().gate_idle, LIMIT)
        .expect("action finished");
    h.settle();
    assert_eq!(
        h.buffer("main.rs"),
        format!("// top\n{}", TEXT.replace("let x", "let renamed"))
    );
}

#[test]
fn a_file_changed_while_the_action_picker_waits_refuses_the_action() {
    let Some((mut h, server)) = harness() else { return };
    init_lua(&mut h, r#"ned.keymap.set("global", "<f5>", "lsp.code_actions")"#);
    h.fixture().write("src/closed.rs", "let x;\n").expect("a file");
    let [main, closed] = ["src/main.rs", "src/closed.rs"].map(|path| uri_of(&h, path));
    let edit = serde_json::json!({"documentChanges": [
        document_edit(&main, None, &[text_edit(1, 8, 9, "renamed")]),
        document_edit(&closed, None, &[text_edit(0, 0, 3, "const")]),
    ]});
    let actions = serde_json::json!([
        {"title": "Rename", "isPreferred": true, "edit": edit},
        {"title": "Other", "data": 2},
    ]);
    let answer = format!("textDocument/codeAction={actions}");
    let args = [
        "--quiet",
        "--capability",
        "codeActionProvider=true",
        "--answer",
        &answer,
    ];
    let main = attach(&mut h, &server, &args);
    h.wait_for(|h| phase(h, main) == Some(ServerPhase::Running), LIMIT)
        .expect("running");
    h.settle();
    h.keys("<f5>");
    h.wait_for(|h| h.screen().contains("default Rename"), LIMIT)
        .unwrap_or_else(|_| panic!("{}", h.screen()));
    let above = "// a line above\nlet x;\n";
    h.fixture().write("src/closed.rs", above).expect("written");
    h.keys("RET");
    h.wait_for(|h| logged(h, "No changes applied"), LIMIT)
        .unwrap_or_else(|_| panic!("{}", h.screen()));
    h.wait_for(|h| h.core().activity().gate_idle, LIMIT)
        .expect("action finished");
    h.settle();
    assert_eq!(h.buffer("main.rs"), TEXT);
    let opened = open_at(&mut h, "src/closed.rs");
    assert!(opened.as_deref().is_none_or(|text| text == above), "{opened:?}");
    assert!(!h.screen().contains("Proceed?"), "{}", h.screen());
}

fn lua(h: &mut Harness, source: &str) -> Value {
    let source = source.to_owned();
    h.run("lsp.lua", move |core| async move {
        let vm = Vm::of(&core).expect("the editor has a VM");
        vm.eval(&core, "lsp.lua", &source)
    })
    .expect("the evaluation ran")
    .unwrap_or_else(|err| panic!("{err}"))
}

fn init_lua(h: &mut Harness, source: &str) {
    let source = source.to_owned();
    let report = h
        .run("init.lua", move |core| async move {
            unit::run_source(&core, "init.lua", source.as_bytes(), &UnitOptions::startup())
        })
        .expect("init.lua ran");
    assert!(report.ok(), "{}", report.lines().join("\n"));
}

/// `ned.lsp.request` sends pending changes first.
fn served_through_lua(h: &mut Harness, b: BufferId) -> String {
    let uri = document_uri(h, b).expect("the current file's URI");
    lua(
        h,
        &format!(
            "_G.served = nil
             ned.spawn(function()
               local b = ned.buffer.current()
               _G.served = ned.lsp.request(b, 'ned-test/documentText', {{ uri = '{uri}' }})
             end)",
        ),
    );
    let served = |h: &Harness| {
        let vm = Vm::of(h.core()).expect("the editor has a VM");
        matches!(
            vm.eval(h.core(), "lsp.lua", "return _G.served"),
            Ok(Value::Str(_))
        )
    };
    h.wait_for(served, LIMIT).expect("the server answers");
    match lua(h, "return _G.served") {
        Value::Str(text) => text.to_string(),
        other => panic!("not a text: {other:?}"),
    }
}

fn register(h: &mut Harness, server: &str, args: &[&str]) {
    let mut cmd = format!("{server:?}");
    for arg in args {
        cmd.push_str(&format!(", {arg:?}"));
    }
    lua(
        h,
        &format!(
            "ned.lsp.register {{ name = 'fake', modes = {{ 'rust', 'typescript' }}, cmd = {{ {cmd} }} }}"
        ),
    );
}

fn visit(h: &mut Harness, path: &str) -> BufferId {
    h.keys("C-x C-f");
    h.type_text(path);
    h.keys("RET");
    let name = path.rsplit('/').next().unwrap_or(path);
    h.update(|cx| cx.editor().buffers.by_name(name))
        .expect("the file's buffer")
}

fn run(h: &mut Harness, command: &str) {
    h.keys("M-x");
    h.type_text(command);
    h.keys("RET");
}

fn attach(h: &mut Harness, server: &str, args: &[&str]) -> BufferId {
    attach_file(h, server, args, "src/main.rs")
}

fn attach_file(h: &mut Harness, server: &str, args: &[&str], path: &str) -> BufferId {
    register(h, server, args);
    lua(h, "ned.lsp.enable(true)");
    let b = visit(h, path);
    h.wait_for(|h| attached(h, b), LIMIT)
        .expect("the server attaches");
    b
}

fn attached(h: &Harness, b: BufferId) -> bool {
    h.core()
        .read(|r| server_for(r.editor(), b).is_some())
        .unwrap_or(false)
}

fn request(h: &mut Harness, b: BufferId, method: &str, params: serde_json::Value) -> serde_json::Value {
    let slot: Rc<RefCell<Option<Result<serde_json::Value, String>>>> = Rc::new(RefCell::new(None));
    let filled = Rc::clone(&slot);
    let name = method.to_owned();
    h.update(|cx| {
        cx.spawn(TaskScope::Detached, "test.request", move |core| {
            Box::pin(async move {
                let server = core.read(|r| server_for(r.editor(), b)).ok().flatten();
                let answer = match server {
                    Some(server) => {
                        let cancel = CancelToken::never();
                        match server.ready(&cancel).await {
                            Ok(_) => {
                                let params = RawJson::encode(&params).expect("params encode");
                                server
                                    .request_raw(&name, Some(params), &cancel)
                                    .await
                                    .map_err(|err| err.to_string())
                                    .and_then(|raw| raw.decode().map_err(|err| err.to_string()))
                            }
                            Err(err) => Err(err.to_string()),
                        }
                    }
                    None => Err("no server".to_owned()),
                };
                *filled.borrow_mut() = Some(answer);
            })
        });
    });
    h.wait_for(|_| slot.borrow().is_some(), LIMIT)
        .expect("the server answers");
    slot.take()
        .expect("an answer")
        .unwrap_or_else(|err| panic!("{method}: {err}"))
}

type Slot = Rc<RefCell<Option<Result<serde_json::Value, String>>>>;

fn request_later(h: &mut Harness, b: BufferId, method: &str, params: serde_json::Value) -> Slot {
    request_until(h, b, method, params, CancelToken::never())
}

fn request_until(
    h: &mut Harness,
    b: BufferId,
    method: &str,
    params: serde_json::Value,
    cancel: CancelToken,
) -> Slot {
    let slot = Slot::default();
    let filled = Rc::clone(&slot);
    let name = method.to_owned();
    h.update(|cx| {
        cx.spawn(TaskScope::Detached, "test.request", move |core| {
            Box::pin(async move {
                let server = core.read(|r| server_for(r.editor(), b)).ok().flatten();
                let answer = match server {
                    Some(server) => {
                        let params = RawJson::encode(&params).expect("params encode");
                        server
                            .request_raw(&name, Some(params), &cancel)
                            .await
                            .map_err(|err| err.to_string())
                            .and_then(|raw| raw.decode().map_err(|err| err.to_string()))
                    }
                    None => Err("no server".to_owned()),
                };
                *filled.borrow_mut() = Some(answer);
            })
        });
    });
    slot
}

fn document_uri(h: &mut Harness, b: BufferId) -> Option<ned_lsp::Uri> {
    h.update(|cx| {
        let file = cx.editor().buffers.get(b)?.file.as_ref()?;
        ned_lsp::Uri::from_file_path(&file.path).ok()
    })
}

/// This raw request leaves pending buffer changes unsent.
fn served(h: &mut Harness, b: BufferId) -> Option<String> {
    let uri = document_uri(h, b)?;
    let text = request(h, b, "ned-test/documentText", serde_json::json!({ "uri": uri }));
    text.as_str().map(str::to_owned)
}

#[test]
fn rename_refuses_an_unsent_dirty_file_by_name() {
    let Some((mut h, server)) = harness() else { return };
    h.fixture().write("notes.txt", "name here\n").unwrap();
    let notes = visit(&mut h, "notes.txt");
    h.keys("M-<").type_text("keep this\n");
    let uri = ned_lsp::Uri::from_file_path(&h.path("notes.txt")).unwrap();
    let answer = serde_json::json!({"changes": {uri.as_str(): [{
        "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 4}},
        "newText": "renamed"
    }]}});
    let b = attach(
        &mut h,
        &server,
        &[
            "--capability",
            "renameProvider=true",
            "--answer",
            &format!("textDocument/rename={answer}"),
        ],
    );
    assert!(!attached(&h, notes));
    assert_eq!(served(&mut h, b).as_deref(), Some(TEXT));
    run(&mut h, "lsp.rename");
    h.type_text("renamed").keys("RET");
    h.wait_for(
        |h| {
            h.core()
                .read(|r| {
                    r.editor().messages.lines().any(|line| {
                        line.contains("Renamed ") || (line.contains("notes.txt") && line.contains("changed"))
                    })
                })
                .unwrap()
        },
        LIMIT,
    )
    .expect("rename finished");
    h.update(|cx| {
        assert!(
            cx.editor()
                .messages
                .lines()
                .any(|line| line.contains("notes.txt") && line.contains("changed")),
            "rename should refuse the dirty file by name"
        );
    });
    assert_eq!(h.buffer("notes.txt"), "keep this\nname here\n");
}

fn uri_of(h: &Harness, path: &str) -> String {
    let uri = ned_lsp::Uri::from_file_path(&h.path(path)).expect("a URI");
    uri.as_str().to_owned()
}

#[expect(
    clippy::disallowed_methods,
    reason = "the test thread looks at its private fixture, outside the core"
)]
fn exists(h: &Harness, path: &str) -> bool {
    h.path(path).exists()
}

#[expect(
    clippy::disallowed_methods,
    reason = "the test thread changes its private fixture, outside the core"
)]
fn remove(h: &Harness, path: &str) {
    std::fs::remove_file(h.path(path)).expect("a file to remove");
}

fn text_edit(line: u32, from: u32, to: u32, new: &str) -> serde_json::Value {
    serde_json::json!({
        "range": {"start": {"line": line, "character": from}, "end": {"line": line, "character": to}},
        "newText": new
    })
}

fn document_edit(uri: &str, version: Option<i32>, edits: &[serde_json::Value]) -> serde_json::Value {
    serde_json::json!({"textDocument": {"uri": uri, "version": version}, "edits": edits})
}

fn attach_renaming(h: &mut Harness, server: &str, path: &str, edit: &serde_json::Value) -> BufferId {
    // The request must outlast the confirmation prompt.
    lua(h, "ned.opt.lsp.request_timeout_ms = 3600000");
    let answer = format!("textDocument/rename={edit}");
    let args = [
        "--quiet",
        "--capability",
        "renameProvider=true",
        "--answer",
        &answer,
    ];
    let b = attach_file(h, server, &args, path);
    h.wait_for(|h| phase(h, b) == Some(ServerPhase::Running), LIMIT)
        .expect("the server runs");
    h.settle();
    b
}

fn show(h: &mut Harness, path: &str) -> BufferId {
    let path = h.path(path);
    let shown = h.run("visit", move |core| async move {
        let view = core
            .read(|r| {
                let ed = r.editor();
                ed.focused_frame().and_then(|f| ed.focused_view(f))
            })
            .expect("the editor is free")
            .expect("a window");
        ned_core::files::visit::find(&core, view, &path, &CancelToken::detached()).await
    });
    h.settle();
    shown.expect("the visit ends").expect("the file's buffer")
}

fn show_attached(h: &mut Harness, path: &str) -> BufferId {
    let b = show(h, path);
    h.wait_for(|h| attached(h, b), LIMIT).expect("attached");
    b
}

fn rename_symbol(h: &mut Harness) {
    run(h, "lsp.rename");
    h.type_text("renamed").keys("RET");
}

/// Long prompts may show only the end or just the operation counts.
fn shows_edit_question(screen: &str) -> bool {
    // The fixture's path decides where the question wraps.
    let screen = screen.replace('\n', "");
    screen.contains("Proceed?") || screen.contains("from the server (")
}

fn asked(h: &mut Harness) {
    h.wait_for(|h| shows_edit_question(&h.screen()), LIMIT)
        .unwrap_or_else(|_| panic!("no question: {}\n{}", h.screen(), messages(h)));
}

fn messages(h: &Harness) -> String {
    let lines = h.core().read(|r| {
        let lines = r.editor().messages.lines();
        lines.map(|line| line.to_string()).collect::<Vec<_>>()
    });
    lines.expect("the editor is free").join("\n")
}

fn logged(h: &Harness, part: &str) -> bool {
    h.core()
        .read(|r| r.editor().messages.lines().any(|line| line.contains(part)))
        .expect("the editor is free")
}

fn rename_ended(h: &mut Harness) -> String {
    let last = |h: &Harness| {
        let ended = [
            "Renamed `",
            "No changes applied",
            "Still pending",
            "changed while",
        ];
        h.core()
            .read(|r| {
                let lines = r.editor().messages.lines();
                lines
                    .filter(|line| ended.iter().any(|part| line.contains(part)))
                    .last()
                    .map(|line| line.to_string())
            })
            .expect("the editor is free")
    };
    h.wait_for(|h| last(h).is_some(), LIMIT)
        .unwrap_or_else(|_| panic!("the rename did not end: {}", h.screen()));
    h.settle();
    last(h).expect("the last line")
}

fn undone(h: &mut Harness, path: &str) -> String {
    let b = show(h, path);
    h.update(|cx| {
        let ed = cx.editor();
        let view = ed
            .focused_frame()
            .and_then(|f| ed.focused_view(f))
            .expect("a window");
        assert_eq!(ed.views[view].buffer, b);
        ned_core::edit::commit::undo(cx, view, 1, false).expect("an undo");
    });
    h.settle();
    h.buffer(path.rsplit('/').next().unwrap_or(path))
}

/// Make a local edit without giving the server time to hear about it.
fn insert(h: &mut Harness, b: BufferId, at: usize, text: &str) {
    h.update(|cx| cx.edit(b).expect("writable").insert(at, text).expect("inside"));
}

#[test]
fn a_rename_edits_open_and_closed_files_with_one_undo_step_each() {
    for ordered in [true, false] {
        let Some((mut h, server)) = harness() else { return };
        const MAIN: &str = "fn main() {\n    let x = 1;\n    use_it(x);\n}\n";
        const LIB: &str = "pub fn x() {}\n";
        const CLOSED: &str = "let x = x;\nx();\n";
        h.fixture().write("src/main.rs", MAIN).expect("a file");
        h.fixture().write("src/lib.rs", LIB).expect("a file");
        h.fixture().write("src/closed.rs", CLOSED).expect("a file");
        let [main, lib, closed] = ["src/main.rs", "src/lib.rs", "src/closed.rs"].map(|path| uri_of(&h, path));
        let main_edits = [text_edit(2, 11, 12, "renamed"), text_edit(1, 8, 9, "renamed")];
        let lib_edits = [text_edit(0, 7, 8, "renamed"), text_edit(0, 0, 3, "crate")];
        let closed_edits = [
            text_edit(0, 4, 5, "renamed"),
            text_edit(0, 8, 9, "renamed"),
            text_edit(1, 0, 1, "renamed"),
        ];
        let edit = if ordered {
            serde_json::json!({"documentChanges": [
                document_edit(&main, Some(1), &main_edits),
                document_edit(&lib, Some(1), &lib_edits),
                document_edit(&closed, None, &closed_edits),
            ]})
        } else {
            serde_json::json!({"changes": {
                main.as_str(): main_edits, lib.as_str(): lib_edits, closed.as_str(): closed_edits
            }})
        };
        attach_renaming(&mut h, &server, "src/main.rs", &edit);
        show_attached(&mut h, "src/lib.rs");
        show(&mut h, "src/main.rs");
        on_x(&mut h);
        rename_symbol(&mut h);
        asked(&mut h);
        h.keys("y");
        rename_ended(&mut h);
        assert_eq!(
            h.buffer("main.rs"),
            "fn main() {\n    let renamed = 1;\n    use_it(renamed);\n}\n"
        );
        assert_eq!(h.buffer("lib.rs"), "crate fn renamed() {}\n");
        assert_eq!(h.buffer("closed.rs"), "let renamed = renamed;\nrenamed();\n");
        assert_eq!(
            h.fixture().read("src/closed.rs").as_deref(),
            Some(CLOSED),
            "nothing is saved"
        );
        assert_eq!(undone(&mut h, "src/main.rs"), MAIN);
        assert_eq!(undone(&mut h, "src/lib.rs"), LIB);
        assert_eq!(undone(&mut h, "src/closed.rs"), CLOSED);
    }
}

#[test]
fn a_document_keeps_its_version_across_its_rename() {
    let Some((mut h, server)) = harness() else { return };
    let (main, moved) = (uri_of(&h, "src/main.rs"), uri_of(&h, "src/moved.rs"));
    let edit = serde_json::json!({"documentChanges": [
        document_edit(&main, Some(1), &[text_edit(1, 8, 9, "renamed")]),
        {"kind": "rename", "oldUri": main, "newUri": moved},
        document_edit(&moved, Some(1), &[text_edit(0, 3, 7, "start")]),
    ]});
    let b = attach_renaming(&mut h, &server, "src/main.rs", &edit);
    rename_symbol(&mut h);
    asked(&mut h);
    h.keys("y");
    let ended = rename_ended(&mut h);
    assert!(ended.contains("Renamed"), "{ended}");
    assert_eq!(h.buffer("moved.rs"), "fn start() {\n    let renamed = 1;\n}\n");
    assert!(!exists(&h, "src/main.rs"));
    assert_eq!(h.fixture().read("src/moved.rs").as_deref(), Some(TEXT));
    let to = h.path("src/moved.rs");
    assert_eq!(h.update(|cx| cx.editor().buffers.visiting(&to)), Some(b));
    h.wait_for(|h| attached(h, b), LIMIT).expect("attached again");
    assert_eq!(
        served(&mut h, b).as_deref(),
        Some("fn start() {\n    let renamed = 1;\n}\n")
    );
}

#[test]
fn a_targeted_action_checks_the_resolved_kind_before_editing_or_running_a_command() {
    for changed in [true, false] {
        let Some((mut h, server)) = harness() else { return };
        let uri = uri_of(&h, "src/main.rs");
        let mut action = serde_json::json!({
            "title": "Organize",
            "edit": {"changes": {uri.as_str(): [text_edit(1, 8, 9, "renamed")]}},
            "command": {"title": "Apply", "command": "apply"}
        });
        if changed {
            action["kind"] = serde_json::json!("quickfix");
        }
        let resolved = format!("codeAction/resolve={action}");
        let main = attach(
            &mut h,
            &server,
            &[
                "--quiet",
                "--log-requests",
                "--capability",
                "codeActionProvider=true",
                "--answer",
                r#"textDocument/codeAction=[{"title":"Organize","kind":"source.organizeImports.all","data":1},{"title":"Fix","kind":"quickfix","data":2}]"#,
                "--answer",
                &resolved,
            ],
        );
        h.wait_for(|h| phase(h, main) == Some(ServerPhase::Running), LIMIT)
            .expect("attached");
        run(&mut h, "lsp.code_action_organize_imports");
        if changed {
            h.wait_for(|h| h.echo().as_deref() == Some("No code actions here"), LIMIT)
                .expect("refused");
            assert_eq!(h.buffer("main.rs"), TEXT);
            assert!(requests_for(&mut h, main, "workspace/executeCommand").is_empty());
        } else {
            run_until(&mut h, "the resolved command", |h| {
                !requests_for(h, main, "workspace/executeCommand").is_empty()
            });
            assert_eq!(h.buffer("main.rs"), TEXT.replace("let x", "let renamed"));
        }
        assert_eq!(requests_for(&mut h, main, "codeAction/resolve").len(), 1);
    }
}

#[test]
fn an_action_s_command_runs_on_the_text_its_edit_left() {
    let Some((mut h, server)) = harness() else { return };
    let uri = ned_lsp::Uri::from_file_path(&h.path("src/main.rs")).expect("a URI");
    let answer = format!(
        r#"textDocument/codeAction=[{{"title":"Rename","edit":{{"changes":{{"{uri}":[{{"range":{{"start":{{"line":1,"character":8}},"end":{{"line":1,"character":9}}}},"newText":"renamed"}}]}}}},"command":{{"title":"Fix","command":"apply"}}}}]"#
    );
    let main = attach(
        &mut h,
        &server,
        &[
            "--quiet",
            "--log-requests",
            "--capability",
            "codeActionProvider=true",
            "--answer",
            &answer,
        ],
    );
    h.wait_for(|h| phase(h, main) == Some(ServerPhase::Running), LIMIT)
        .expect("attached");
    run(&mut h, "lsp.code_action_quickfix");
    h.wait_for(|h| h.screen().contains("Pick an action"), LIMIT)
        .expect("an action without a kind needs a choice");
    assert_eq!(h.buffer("main.rs"), TEXT);
    h.keys("RET");
    run_until(&mut h, "the command", |h| {
        requests_for(h, main, "workspace/executeCommand").len() == 1
    });
    assert_eq!(h.buffer("main.rs"), TEXT.replace("let x", "let renamed"));
    let command = &requests_for(&mut h, main, "workspace/executeCommand")[0];
    assert_eq!(command["changed"], 1, "the edit went first: {command}");
}

#[test]
fn a_code_action_that_calls_back_for_an_edit_keeps_its_own_confirmation() {
    use serde_json::json;

    for (count, key) in [(1, "y"), (24, "n")] {
        let Some((mut h, server)) = harness() else { return };
        let create = |i| json!({"kind": "create", "uri": uri_of(&h, &format!("src/generated{i}.rs"))});
        let changes = (0..count).map(create).collect::<Vec<_>>();
        let actions = json!([{
            "title": "Generate",
            "command": {"title": "Generate", "command": "ned-test/ask", "arguments": [apply_edit(&changes.into())]}
        }]);
        let answer = format!("textDocument/codeAction={actions}");
        let main = attach(
            &mut h,
            &server,
            &[
                "--quiet",
                "--capability",
                "codeActionProvider=true",
                "--answer",
                &answer,
            ],
        );
        h.wait_for(|h| phase(h, main) == Some(ServerPhase::Running), LIMIT)
            .expect("attached");
        run(&mut h, "lsp.code_actions");
        h.wait_for(|h| h.screen().contains("Pick an action"), LIMIT)
            .expect("action picker");
        h.keys("RET");
        asked(&mut h);
        if count > 1 {
            h.keys("v").settle();
            assert!(h.screen().contains("Server operations"), "{}", h.screen());
            h.keys("RET");
            asked(&mut h);
        }
        h.keys(key);
        h.wait_for(|h| h.core().activity().gate_idle, LIMIT)
            .expect("command finished");
        assert_eq!(exists(&h, "src/generated0.rs"), key == "y");
        assert_eq!(h.buffer("main.rs"), TEXT);

        // The next request on the same connection has no waiting command.
        let change = json!([{"kind": "create", "uri": uri_of(&h, "src/later.rs")}]);
        let (_, slot) = server_edit(&mut h, main, &change);
        h.keys("n");
        assert_eq!(h.buffer("main.rs"), format!("n{TEXT}"));
        asked_by_server(&mut h);
        h.keys("M-n");
        assert_eq!(answered(&mut h, &slot)["applied"], false);
    }
}

const PULL: &[&str] = &[
    "--quiet",
    "--log-requests",
    "--capability",
    r#"diagnosticProvider={"interFileDependencies":false,"workspaceDiagnostics":false}"#,
    "--answer",
    r#"textDocument/diagnostic={"kind":"full","items":[{"message":"pulled","data":2,"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":2}}}]}"#,
];

fn wait_for_pull(h: &mut Harness) {
    h.wait_for(
        |h| {
            !h.core()
                .live_tasks()
                .iter()
                .any(|(name, _)| name.as_ref() == "lsp.pull_diagnostics")
        },
        LIMIT,
    )
    .expect("the diagnostic request ended");
}

/// A compiler push and a native pull can refer to different edits and arrive in either order.
#[test]
fn pushes_and_pulls_keep_independent_results() {
    for hold_pull in [false, true] {
        let Some((mut h, server)) = harness() else { return };
        let mut args = PULL.to_vec();
        let hold = format!("textDocument/diagnostic={}", h.path("release").display());
        if hold_pull {
            args.extend(["--hold", &hold]);
        }
        let b = attach(&mut h, &server, &args);
        let count = |h: &mut Harness| requests_for(h, b, "textDocument/diagnostic").len();
        run_until(&mut h, "the opening pull", |h| count(h) == 1);
        let uri = uri_of(&h, "src/main.rs");
        insert_above(&mut h, b, "// top\n");
        assert_eq!(served_through_lua(&mut h, b), format!("// top\n{TEXT}"));
        let range = serde_json::json!({"start":{"line":0,"character":0},"end":{"line":0,"character":2}});
        let compiler = serde_json::json!({"range":range, "message":"compiler"});
        if hold_pull {
            let params = serde_json::json!({"uri": uri, "version": 2, "diagnostics":[compiler]});
            request(&mut h, b, "ned-test/publish", params);
            h.fixture()
                .write("release", "")
                .expect("let the older pull finish");
            wait_for_pull(&mut h);
            assert_eq!(diagnostics(&h, b), ["compiler", "pulled"]);
        } else {
            h.advance(Duration::from_millis(600));
            run_until(&mut h, "the second pull", |h| count(h) == 2);
            wait_for_pull(&mut h);
            let params = serde_json::json!({"uri": uri, "version": 1, "diagnostics":[compiler]});
            request(&mut h, b, "ned-test/publish", params);
            h.settle();
            assert_eq!(diagnostics(&h, b), ["pulled", "compiler"]);
        }
        let params = serde_json::json!({"uri": uri, "version": 2, "diagnostics":[]});
        request(&mut h, b, "ned-test/publish", params);
        h.settle();
        assert_eq!(diagnostics(&h, b), ["pulled"]);
    }
}

#[test]
fn code_actions_use_current_payloads_for_one_display_row() {
    let Some((mut h, server)) = harness() else { return };
    let mut args = PULL.to_vec();
    args.extend([
        "--capability",
        "codeActionProvider=true",
        "--answer",
        "textDocument/codeAction=[]",
    ]);
    let b = attach(&mut h, &server, &args);
    let count = |h: &mut Harness| requests_for(h, b, "textDocument/diagnostic").len();
    run_until(&mut h, "the opening pull", |h| count(h) == 1);
    wait_for_pull(&mut h);
    let uri = uri_of(&h, "src/main.rs");
    let range = serde_json::json!({"start":{"line":0,"character":0},"end":{"line":0,"character":2}});
    let push = |h: &mut Harness, version: i32, data: i32| {
        let params = serde_json::json!({
            "uri": uri, "version": version,
            "diagnostics": [{"message": "pulled", "range": range, "data": data}]
        });
        request(h, b, "ned-test/publish", params);
        h.settle();
    };
    let payloads = |h: &mut Harness| {
        assert_eq!(diagnostics(h, b), ["pulled"]);
        run(h, "lsp.code_actions");
        h.wait_for(|h| h.core().activity().gate_idle, LIMIT)
            .expect("code actions");
        let requests = requests_for(h, b, "textDocument/codeAction");
        let sent = &requests.last().expect("a code action request")["params"]["context"]["diagnostics"];
        sent.as_array()
            .expect("diagnostics")
            .iter()
            .map(|d| d["data"].as_i64().unwrap())
            .collect::<Vec<_>>()
    };
    push(&mut h, 1, 1);
    h.update(|cx| {
        cx.edit(b)
            .and_then(|mut tx| tx.insert(TEXT.len(), "// end\n"))
            .expect("append")
    });
    assert_eq!(served_through_lua(&mut h, b), format!("{TEXT}// end\n"));
    h.advance(Duration::from_millis(600));
    run_until(&mut h, "the second pull", |h| count(h) == 2);
    wait_for_pull(&mut h);
    assert_eq!(payloads(&mut h), [2]);
    push(&mut h, 2, 3);
    assert_eq!(payloads(&mut h), [3, 2]);
    push(&mut h, 2, 2);
    assert_eq!(payloads(&mut h), [2]);
}

fn diagnostics(h: &Harness, b: BufferId) -> Vec<String> {
    h.core()
        .read(|r| {
            let snapshot = r.editor().diagnostics.snapshot();
            snapshot.of(b).iter().map(|d| d.message.to_string()).collect()
        })
        .unwrap_or_default()
}

fn requests_for(h: &mut Harness, b: BufferId, method: &str) -> Vec<serde_json::Value> {
    let all = request(h, b, "ned-test/requests", serde_json::Value::Null);
    all.as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["method"] == method)
        .cloned()
        .collect()
}

const SAVE_ONLY: &str = r#"textDocumentSync={"openClose":true,"change":0,"save":{"includeText":true}}"#;

fn on_x(h: &mut Harness) {
    lua(
        h,
        "local v = ned.view.current(); v:set_selections({ v.buffer:text():find('x', 1, true) - 1 })",
    );
}

fn wait_for_hover(h: &mut Harness) {
    h.wait_for(
        |h| {
            !h.core()
                .live_tasks()
                .iter()
                .any(|(name, _)| name.as_ref() == "lsp at point")
        },
        LIMIT,
    )
    .expect("hover finished");
}

#[test]
fn an_idle_hover_leaves_the_search_prompt_visible() {
    let Some((mut h, server)) = harness() else { return };
    let b = attach(&mut h, &server, &["--quiet", "--log-requests"]);
    h.wait_for(|h| phase(h, b) == Some(ServerPhase::Running), LIMIT)
        .expect("running");
    lua(&mut h, "ned.opt.lsp.at_point = true");
    run(&mut h, "search.forward");
    h.type_text("ma");
    h.advance(Duration::from_millis(500));
    run_until(&mut h, "hover during search", |h| {
        !requests_for(h, b, "textDocument/hover").is_empty()
    });
    wait_for_hover(&mut h);
    assert_eq!(h.echo().as_deref(), Some("ma  Search  1/1"));
    h.keys("C-g");
    on_x(&mut h);
    h.advance(Duration::from_millis(500));
    h.wait_for(|h| h.echo().as_deref() == Some("ned-test hover"), LIMIT)
        .expect("hover resumes after search");
}

#[test]
fn a_late_hover_preserves_the_message_after_a_window_switch() {
    let Some((mut h, server)) = harness() else { return };
    let hold = format!("textDocument/hover={}", h.path("release").display());
    let b = attach(&mut h, &server, &["--quiet", "--log-requests", "--hold", &hold]);
    h.wait_for(|h| phase(h, b) == Some(ServerPhase::Running), LIMIT)
        .expect("running");
    lua(&mut h, "_G.other = ned.view.current():split('below')");
    h.settle();
    lua(&mut h, "ned.opt.lsp.at_point = true");
    on_x(&mut h);
    h.advance(Duration::from_millis(500));
    run_until(&mut h, "the pending hover", |h| {
        !requests_for(h, b, "textDocument/hover").is_empty()
    });
    lua(&mut h, "other:select()");
    h.update(|cx| cx.editor().message("new window"));
    h.fixture().write("release", "").expect("release the hover");
    wait_for_hover(&mut h);
    assert_eq!(h.echo().as_deref(), Some("new window"));
}

/// Only a save carrying text makes version 1 ambiguous.
#[test]
fn a_versioned_edit_requires_one_known_text() {
    for (sync, with_text) in [(SAVE_ONLY, true), ("textDocumentSync=0", false)] {
        let Some((mut h, server)) = harness() else { return };
        let main = attach(&mut h, &server, &["--quiet", "--capability", sync]);
        assert_eq!(served(&mut h, main).as_deref(), Some(TEXT));
        let uri = uri_of(&h, "src/main.rs");
        let edit = apply_edit(&serde_json::json!([main_edit(&uri, Some(1))]));
        insert_above(&mut h, main, "// top\n");
        h.keys("C-x C-s");
        run_until(&mut h, "didSave", |h| stat(h, main, "saved") == 1);
        let edited = format!("// top\n{TEXT}");
        assert_eq!(
            served(&mut h, main).as_deref(),
            Some(if with_text { edited.as_str() } else { TEXT })
        );
        let answer = request(&mut h, main, "ned-test/ask", edit);
        assert_eq!(answer["result"]["applied"], !with_text, "{answer}");
        if with_text {
            assert_eq!(answer["result"]["failedChange"], 0);
            assert_eq!(h.buffer("main.rs"), edited);
        } else {
            assert_eq!(h.buffer("main.rs"), edited.replace("let x", "let renamed"));
        }
    }
}

/// The save sent the first header, so only the second needs mapping.
#[test]
fn a_cross_file_rename_uses_the_text_sent_during_a_slow_save() {
    let Some((mut h, server, storage)) = observed_server() else {
        return;
    };
    h.fixture()
        .write("src/lib.rs", "fn call() { main(); }\n")
        .expect("a caller");
    let uri = uri_of(&h, "src/main.rs");
    let edit = serde_json::json!({"changes": {uri.as_str(): [text_edit(1, 3, 7, "renamed")]}});
    let answer = format!("textDocument/rename={edit}");
    let main = attach(
        &mut h,
        &server,
        &[
            "--quiet",
            "--capability",
            SAVE_ONLY,
            "--capability",
            "renameProvider=true",
            "--answer",
            &answer,
        ],
    );
    assert_eq!(served(&mut h, main).as_deref(), Some(OBSERVED));
    insert_above(&mut h, main, "// first\n");
    storage.pause();
    h.keys("C-x C-s");
    storage.wait(&mut h);
    insert_above(&mut h, main, "// second\n");
    storage.release.notify_one();
    run_until(&mut h, "the slow save", |h| stat(h, main, "saved") == 1);
    assert_eq!(served(&mut h, main), Some(format!("// first\n{OBSERVED}")));
    let lib = show_attached(&mut h, "src/lib.rs");
    assert_eq!(server_id(&h, main), server_id(&h, lib));
    lua(&mut h, "ned.view.current():set_selections({ 12 })");
    rename_symbol(&mut h);
    let ended = rename_ended(&mut h);
    assert!(ended.contains("Renamed"), "{ended}");
    assert_eq!(
        h.buffer("main.rs"),
        format!("// second\n// first\n{}", OBSERVED.replace("main", "renamed"))
    );
}

#[test]
fn a_change_during_the_start_of_a_server_that_takes_none_is_not_taken_for_sent() {
    let Some((mut h, server)) = harness() else { return };
    let hold = format!("initialize={}", h.path("ready").display());
    let main = attach(
        &mut h,
        &server,
        &[
            "--quiet",
            "--log-requests",
            "--sync",
            "none",
            "--capability",
            "renameProvider=true",
            "--hold",
            &hold,
        ],
    );
    insert_above(&mut h, main, "// top\n");
    h.fixture().write("ready", "").unwrap();
    assert_eq!(served(&mut h, main).as_deref(), Some(TEXT));
    on_x(&mut h);
    run(&mut h, "lsp.rename");
    h.wait_for(|h| h.core().activity().gate_idle, LIMIT)
        .expect("refused");
    assert!(requests_for(&mut h, main, "textDocument/rename").is_empty());
    assert_eq!(h.buffer("main.rs"), format!("// top\n{TEXT}"));
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "the test's thread copies the server before it starts"
)]
fn a_relative_server_program_is_looked_up_where_it_runs() {
    for (dir, starts) in [("tools", true), ("src/tools", false)] {
        let Some((mut h, server)) = harness() else { return };
        one_project(&h);
        h.fixture()
            .write(&format!("{dir}/.keep"), "")
            .expect("the directory");
        let name = format!("local-lsp{}", std::env::consts::EXE_SUFFIX);
        std::fs::copy(&server, h.path(&format!("{dir}/{name}"))).expect("the server's copy");
        lua(
            &mut h,
            &format!(
                "ned.lsp.register {{ name = 'fake', modes = {{ 'rust' }}, cmd = {{ './tools/{name}', '--quiet' }} }}
                 ned.lsp.enable(true)"
            ),
        );
        let main = visit(&mut h, "src/main.rs");
        let missing = |h: &Harness| h.buffer("Messages").contains("No language server for rust");
        h.wait_for(
            |h| phase(h, main) == Some(ServerPhase::Running) || missing(h) || server_failed(h),
            LIMIT,
        )
        .expect("the lookup ended");
        assert_eq!(
            (phase(&h, main) == Some(ServerPhase::Running), missing(&h)),
            (starts, !starts),
            "{dir}: {}",
            h.buffer("Messages")
        );
    }
}

fn server_failed(h: &Harness) -> bool {
    h.buffer("Messages").contains(" failed: ")
}

#[test]
fn a_hard_link_reaches_the_open_buffer_without_replacing_the_file() {
    for create in [false, true] {
        let Some((mut h, server, _)) = observed_server() else {
            return;
        };
        let b = attach(&mut h, &server, &["--quiet"]);
        let names = ["src/main.rs", "src/alias.rs"];
        let [main, alias] = names.map(|name| h.fixture().path(name));
        ned_platform::fs::ops::hard_link(&main, &alias).expect("a second name");
        let uri = uri_of(&h, names[1]);
        let mut changes = vec![document_edit(&uri, None, &[text_edit(0, 0, 0, "new ")])];
        if create {
            let overwrite = serde_json::json!({
                "kind": "create", "uri": uri, "options": { "overwrite": true }
            });
            changes.insert(0, overwrite);
        }
        let slot = request_later(&mut h, b, "ned-test/ask", apply_edit(&changes.into()));
        if !create {
            asked_by_server(&mut h);
            h.keys("M-y");
        }
        let result = answered(&mut h, &slot);
        for name in names {
            assert_eq!(h.fixture().read(name).as_deref(), Some(OBSERVED), "{name}");
        }
        assert_eq!(result["applied"], !create, "{result}");
        if create {
            assert_eq!(h.buffer("main.rs"), OBSERVED);
        } else {
            assert_eq!(h.buffer("main.rs"), format!("new {OBSERVED}"));
        }
    }
}

#[test]
fn an_edit_that_replaces_files_or_names_a_path_twice_is_refused_at_once() {
    let Some((mut h, server)) = harness() else { return };
    lua(&mut h, "ned.opt.lsp.request_timeout_ms = 3600000");
    h.fixture().write("old/a.rs", "let x;\n").expect("a file");
    let main = attach(&mut h, &server, &["--quiet"]);
    let rename = |from: &str, to: &str, options: serde_json::Value| {
        let [from, to] = [from, to].map(|path| uri_of(&h, path));
        serde_json::json!({"kind": "rename", "oldUri": from, "newUri": to, "options": options})
    };
    let one = |kind: &str, path: &str, options: serde_json::Value| serde_json::json!({"kind": kind, "uri": uri_of(&h, path), "options": options});
    let (none, overwrite) = (serde_json::json!({}), serde_json::json!({"overwrite": true}));
    let recursive = serde_json::json!({"recursive": true, "ignoreIfNotExists": true});
    let refused = [
        (
            vec![one("create", "src/main.rs", overwrite.clone())],
            "which exists",
        ),
        (vec![rename("old/a.rs", "src/lib.rs", overwrite)], "which exists"),
        (vec![one("delete", "old", recursive)], "no regular file"),
        (
            vec![rename("src/gone.rs", "src/new.rs", none.clone())],
            "not there",
        ),
        (vec![one("delete", "src/gone.rs", none.clone())], "not there"),
        (
            // How gopls renames a package file by file.
            vec![
                rename("old/a.rs", "new/a.rs", none.clone()),
                one("delete", "old", none),
            ],
            "inside it",
        ),
    ];
    for (mut changes, why) in refused {
        let edit = document_edit(&uri_of(&h, "src/lib.rs"), None, &[text_edit(0, 7, 10, "renamed")]);
        changes.insert(0, edit);
        let slot = request_later(&mut h, main, "ned-test/ask", apply_edit(&changes.into()));
        let answer = answered(&mut h, &slot);
        assert_eq!(answer["applied"], serde_json::json!(false), "{why}: {answer}");
        let reason = answer["failureReason"].to_string();
        assert!(
            reason.contains(why) && reason.contains("No changes applied"),
            "{reason}"
        );
    }
    for (path, text) in [
        ("src/main.rs", TEXT),
        ("src/lib.rs", "pub fn lib() {}\n"),
        ("old/a.rs", "let x;\n"),
    ] {
        assert_eq!(h.fixture().read(path).as_deref(), Some(text), "{path}");
    }
    assert!(!exists(&h, "new"));
    assert!(h.update(|cx| cx.editor().buffers.by_name("lib.rs")).is_none());
}

/// Keep the server in the project root. Windows won't move a process's working directory.
fn one_project(h: &Harness) {
    h.fixture().write(".project", "").expect("a file");
}

fn main_edit(uri: &str, version: Option<i32>) -> serde_json::Value {
    document_edit(uri, version, &[text_edit(1, 8, 9, "renamed")])
}

fn open_at(h: &mut Harness, path: &str) -> Option<String> {
    let path = h.path(path);
    h.update(|cx| {
        let ed = cx.editor();
        let b = ed.buffers.visiting(&path)?;
        ed.flush(b);
        let text = ed.buffers.get(b)?.text();
        Some(text.slice(0..text.len()).to_cow().into_owned())
    })
}

/// jdtls renames a package without its subpackages in `ChangeUtil.convertRenamePackcageChange`.
/// It creates and deletes `.temp` because LSP has no operation to create the destination directory.
#[test]
fn a_package_is_renamed_as_jdtls_does() {
    const DIR: &str = "src/main/java/com/example";
    let class = |name: &str| format!("package com.example.old;\n\npublic class {name} {{\n}}\n");
    let app = "package com.example;\n\nimport com.example.old.Alpha;\n\nclass App {\n    Alpha alpha;\n}\n";
    for taken in [None, Some("before"), Some("during the question")] {
        let Some((mut h, server)) = harness() else { return };
        one_project(&h);
        // Avoid fetching a Java grammar for a rename.
        lua(&mut h, r#"ned.opt.mode.files = { ["*.java"] = "text" }"#);
        let at = |path: &str| format!("{DIR}/{path}");
        for (path, text) in [
            ("old/Alpha.java", &class("Alpha")),
            ("old/Beta.java", &class("Beta")),
            ("App.java", &app.to_owned()),
        ] {
            h.fixture().write(&at(path), text).expect("a file");
        }
        let uri = |path: &str| uri_of(&h, &at(path));
        let package =
            |path: &str| document_edit(&uri(path), None, &[text_edit(0, 8, 23, "com.example.fresh")]);
        let edit = serde_json::json!({"documentChanges": [
            document_edit(&uri("App.java"), None, &[text_edit(2, 7, 28, "com.example.fresh.Alpha")]),
            package("old/Alpha.java"),
            package("old/Beta.java"),
            {"kind": "create", "uri": uri("fresh/.temp"),
             "options": {"overwrite": false, "ignoreIfExists": true}},
            {"kind": "rename", "oldUri": uri("old/Alpha.java"), "newUri": uri("fresh/Alpha.java")},
            {"kind": "rename", "oldUri": uri("old/Beta.java"), "newUri": uri("fresh/Beta.java")},
            {"kind": "delete", "uri": uri("fresh/.temp"),
             "options": {"recursive": false, "ignoreIfNotExists": true}},
        ]});
        h.fixture()
            .write("src/main.rs", "old\n")
            .expect("the package name");
        attach_renaming(&mut h, &server, "src/main.rs", &edit);
        let beta = show(&mut h, &at("old/Beta.java"));
        show(&mut h, "src/main.rs");
        if taken == Some("before") {
            h.fixture()
                .write(&at("fresh/Beta.java"), "theirs\n")
                .expect("a file");
        }
        run(&mut h, "lsp.rename");
        h.type_text("fresh").keys("RET");
        if taken != Some("before") {
            asked(&mut h);
            if taken.is_some() {
                h.fixture()
                    .write(&at("fresh/Beta.java"), "theirs\n")
                    .expect("a file");
            }
            h.keys("y");
        }
        let ended = rename_ended(&mut h);
        if taken.is_some() {
            assert!(
                ended.contains("Beta.java") && ended.contains("No changes applied"),
                "{ended}"
            );
            assert_eq!(
                h.fixture().read(&at("fresh/Beta.java")).as_deref(),
                Some("theirs\n")
            );
            for name in ["Alpha", "Beta"] {
                let path = at(&format!("old/{name}.java"));
                let text = class(name);
                assert_eq!(h.fixture().read(&path).as_ref(), Some(&text));
                assert!(open_at(&mut h, &path).is_none_or(|opened| opened == text));
            }
            assert!(!exists(&h, &at("fresh/Alpha.java")));
            let old = h.path(&at("old/Beta.java"));
            assert_eq!(h.update(|cx| cx.editor().buffers.visiting(&old)), Some(beta));
            let opened = open_at(&mut h, &at("App.java"));
            assert!(opened.is_none_or(|text| text == app), "no text changed");
            continue;
        }
        assert!(ended.contains("Renamed"), "{ended}");
        for name in ["Alpha", "Beta"] {
            let (from, to) = (at(&format!("old/{name}.java")), at(&format!("fresh/{name}.java")));
            assert!(!exists(&h, &from) && exists(&h, &to), "{name}");
            let text = class(name).replace("example.old", "example.fresh");
            assert_eq!(open_at(&mut h, &to), Some(text));
        }
        let to = h.path(&at("fresh/Beta.java"));
        assert_eq!(h.update(|cx| cx.editor().buffers.visiting(&to)), Some(beta));
        assert!(!exists(&h, &at("fresh/.temp")));
        let text = app.replace("example.old", "example.fresh");
        assert_eq!(open_at(&mut h, &at("App.java")), Some(text));
    }
}

/// Moving a relative link can redirect the text edit to another file.
#[test]
fn nothing_is_done_to_a_link_or_below_one() {
    let Some((mut h, server)) = harness() else { return };
    lua(&mut h, "ned.opt.lsp.request_timeout_ms = 3600000");
    for path in ["left/target.rs", "right/target.rs"] {
        h.fixture().write(path, "let x;\n").expect("a file");
    }
    if !ned_platform::test_tools::symlink_or_skip("target.rs", h.path("left/link.rs"))
        || !ned_platform::test_tools::symlink_or_skip(h.path("left"), h.path("linked"))
    {
        return;
    }
    let main = attach(&mut h, &server, &["--quiet"]);
    let uri = |path: &str| uri_of(&h, path);
    let rename =
        |from: &str, to: &str| serde_json::json!({"kind": "rename", "oldUri": uri(from), "newUri": uri(to)});
    let edits = [
        vec![
            rename("left/link.rs", "right/link.rs"),
            document_edit(&uri("right/link.rs"), None, &[text_edit(0, 4, 5, "renamed")]),
        ],
        vec![rename("linked/target.rs", "linked/moved.rs")],
        vec![rename("left/target.rs", "linked/moved.rs")],
        vec![serde_json::json!({"kind": "create", "uri": uri("linked/sub/new.rs")})],
        vec![serde_json::json!({"kind": "delete", "uri": uri("linked/target.rs")})],
    ];
    for changes in edits {
        let slot = request_later(&mut h, main, "ned-test/ask", apply_edit(&changes.into()));
        let answer = answered(&mut h, &slot);
        assert_eq!(answer["applied"], serde_json::json!(false), "{answer}");
        let reason = answer["failureReason"].to_string();
        assert!(
            reason.contains("is a symbolic link") && reason.contains("No changes applied"),
            "{reason}"
        );
    }
    for path in ["left/link.rs", "left/target.rs", "right/target.rs"] {
        assert_eq!(h.fixture().read(path).as_deref(), Some("let x;\n"), "{path}");
    }
    assert!(!exists(&h, "left/sub") && !exists(&h, "left/moved.rs"));
}

#[test]
fn a_link_put_in_a_directory_during_the_question_cannot_redirect_a_later_edit() {
    let Some((mut h, server)) = harness() else { return };
    for path in ["old/a.rs", "target.rs", "sub/target.rs"] {
        h.fixture().write(path, "let x;\n").expect("a file");
    }
    let main = attach(&mut h, &server, &["--quiet"]);
    let [old, new, file] = ["old", "sub/new", "sub/new/a.rs"].map(|path| uri_of(&h, path));
    let changes = serde_json::json!([
        {"kind": "rename", "oldUri": old, "newUri": new},
        document_edit(&file, None, &[text_edit(0, 4, 5, "renamed")]),
    ]);
    let (_, slot) = server_edit(&mut h, main, &changes);
    remove(&h, "old/a.rs");
    if !ned_platform::test_tools::symlink_or_skip("../target.rs", h.path("old/a.rs")) {
        return;
    }
    h.keys("M-y");
    let answer = answered(&mut h, &slot);
    assert_eq!(answer["applied"], serde_json::json!(false), "{answer}");
    assert!(exists(&h, "old/a.rs") && !exists(&h, "sub/new"));
    assert!(open_at(&mut h, "old/a.rs").is_none_or(|text| text == "let x;\n"));
}

#[test]
fn a_directory_moves_with_its_open_files_unless_one_is_unsaved() {
    for typed in [None, Some("before the question"), Some("during the question")] {
        let Some((mut h, server)) = harness() else { return };
        one_project(&h);
        h.fixture().write("old/sub/a.rs", "let x;\n").expect("a file");
        let main = attach(&mut h, &server, &["--quiet"]);
        let a = show_attached(&mut h, "old/sub/a.rs");
        let [main_uri, old, new] = ["src/main.rs", "old", "new"].map(|path| uri_of(&h, path));
        let changes = serde_json::json!([
            document_edit(&main_uri, None, &[text_edit(1, 8, 9, "renamed")]),
            {"kind": "rename", "oldUri": old, "newUri": new},
        ]);
        let slot = if typed == Some("before the question") {
            insert(&mut h, a, 0, "typed ");
            request_later(&mut h, main, "ned-test/ask", apply_edit(&changes))
        } else {
            let (_, slot) = server_edit(&mut h, main, &changes);
            if typed.is_some() {
                insert(&mut h, a, 0, "typed ");
            }
            h.keys("M-y");
            slot
        };
        let answer = answered(&mut h, &slot);
        assert_eq!(answer["applied"], serde_json::json!(typed.is_none()), "{answer}");
        if let Some(when) = typed {
            let reason = answer["failureReason"].to_string();
            assert!(
                reason.contains("has unsaved changes") && reason.contains("No changes applied"),
                "{when}: {reason}"
            );
            assert_eq!(h.buffer("main.rs"), TEXT);
            assert_eq!(open_at(&mut h, "old/sub/a.rs").as_deref(), Some("typed let x;\n"));
            assert!(exists(&h, "old") && !exists(&h, "new"));
            continue;
        }
        let to = h.path("new/sub/a.rs");
        assert_eq!(h.update(|cx| cx.editor().buffers.visiting(&to)), Some(a));
        h.wait_for(|h| attached(h, a), LIMIT).expect("attached again");
        insert(&mut h, a, 0, "// ");
        show(&mut h, "new/sub/a.rs");
        h.keys("C-x C-s");
        h.settle();
        assert_eq!(h.fixture().read("new/sub/a.rs").as_deref(), Some("// let x;\n"));
        assert!(!exists(&h, "old"));
    }
}

#[test]
fn an_edit_for_another_version_stops_the_whole_edit() {
    // Even an empty edit must name a valid version of the open document.
    let versions: [(i32, &[serde_json::Value]); 2] = [(0, &[]), (2, &[text_edit(1, 8, 9, "renamed")])];
    for (version, edits) in versions {
        let Some((mut h, server)) = harness() else { return };
        let [lib, main] = ["src/lib.rs", "src/main.rs"].map(|path| uri_of(&h, path));
        let edit = serde_json::json!({"documentChanges": [
            document_edit(&lib, Some(1), &[text_edit(0, 7, 10, "renamed")]),
            document_edit(&main, Some(version), edits),
        ]});
        attach_renaming(&mut h, &server, "src/main.rs", &edit);
        show_attached(&mut h, "src/lib.rs");
        rename_symbol(&mut h);
        let ended = rename_ended(&mut h);
        assert!(
            ended.contains("another version") && ended.contains("No changes applied"),
            "{ended}"
        );
        assert_eq!(h.buffer("lib.rs"), "pub fn lib() {}\n");
        assert_eq!(h.buffer("main.rs"), TEXT);
    }
}

/// gopls uses version 0 for files it read from disk or creates.
#[test]
fn version_zero_of_a_file_that_is_no_document_is_no_version() {
    for made in [false, true] {
        let Some((mut h, server)) = harness() else { return };
        let [main, other] = ["src/main.rs", "src/other.rs"].map(|path| uri_of(&h, path));
        let mut changes = vec![
            document_edit(&main, Some(1), &[text_edit(1, 8, 9, "renamed")]),
            document_edit(&other, Some(0), &[text_edit(0, 0, 0, "// renamed\n")]),
        ];
        if made {
            changes.insert(1, serde_json::json!({"kind": "create", "uri": other}));
        } else {
            h.fixture().write("src/other.rs", "let x;\n").expect("a file");
        }
        let edit = serde_json::json!({"documentChanges": changes});
        attach_renaming(&mut h, &server, "src/main.rs", &edit);
        rename_symbol(&mut h);
        asked(&mut h);
        h.keys("y");
        let ended = rename_ended(&mut h);
        assert!(ended.contains("Renamed"), "{ended}");
        assert_eq!(h.buffer("main.rs"), TEXT.replace("let x", "let renamed"));
        let rest = if made { "" } else { "let x;\n" };
        assert_eq!(h.buffer("other.rs"), format!("// renamed\n{rest}"));
    }
}

/// Run `meanwhile` at the confirmation prompt before agreeing.
fn renamed_while(meanwhile: impl FnOnce(&mut Harness, BufferId)) -> Option<(Harness, String)> {
    let (mut h, server) = harness()?;
    let [main, lib, new] = ["src/main.rs", "src/lib.rs", "src/new.rs"].map(|path| uri_of(&h, path));
    let edit = serde_json::json!({"documentChanges": [
        document_edit(&main, Some(1), &[text_edit(1, 8, 9, "renamed")]),
        document_edit(&lib, Some(1), &[text_edit(0, 7, 10, "renamed")]),
        {"kind": "create", "uri": new, "options": {"ignoreIfExists": true}},
        document_edit(&new, None, &[text_edit(0, 0, 0, "// new\n")]),
    ]});
    attach_renaming(&mut h, &server, "src/main.rs", &edit);
    let lib = show_attached(&mut h, "src/lib.rs");
    rename_symbol(&mut h);
    asked(&mut h);
    meanwhile(&mut h, lib);
    h.keys("y");
    let ended = rename_ended(&mut h);
    Some((h, ended))
}

fn assert_untouched(h: &Harness, ended: &str) {
    assert!(ended.contains("No changes applied"), "{ended}");
    assert_eq!(h.buffer("main.rs"), TEXT);
    assert!(!exists(h, "src/new.rs"));
}

#[test]
fn typing_during_the_question_moves_the_edit_along() {
    let typed = renamed_while(|h, lib| {
        insert(h, lib, 0, "// top\n");
        // Let the server see the change. The pending edit still refers to version 1.
        h.advance(Duration::from_millis(600));
        run_until(h, "the change", |h| stat(h, lib, "changed") == 1);
    });
    let Some((h, ended)) = typed else { return };
    assert!(ended.contains("Renamed"), "{ended}");
    assert_eq!(h.buffer("lib.rs"), "// top\npub fn renamed() {}\n");
    assert_eq!(h.buffer("main.rs"), TEXT.replace("let x", "let renamed"));
    assert_eq!(h.buffer("new.rs"), "// new\n");
    assert_eq!(h.fixture().read("src/new.rs").as_deref(), Some(""));
}

#[test]
fn typing_inside_a_replaced_name_during_the_question_refuses_the_edit() {
    let typed = renamed_while(|h, lib| insert(h, lib, 8, "typed"));
    let Some((h, ended)) = typed else { return };
    assert_untouched(&h, &ended);
    assert_eq!(h.buffer("lib.rs"), "pub fn ltypedib() {}\n");
}

/// Switching out of Rust and back gives the server a new document for the same buffer.
#[test]
fn a_document_opened_again_during_the_question_refuses_the_edit() {
    let reopened = renamed_while(|h, lib| {
        for mode in ["text", "rust"] {
            h.update(|cx| {
                let mode = ned_core::mode::named(cx.editor(), mode).expect("a mode");
                ned_core::mode::activate::set_major(cx, lib, mode).expect("a major mode");
            });
            h.settle();
            let served = mode == "rust";
            h.wait_for(|h| attached(h, lib) == served, LIMIT)
                .unwrap_or_else(|_| panic!("{mode}: {}", h.screen()));
        }
    });
    let Some((h, ended)) = reopened else { return };
    assert_untouched(&h, &ended);
    assert_eq!(h.buffer("lib.rs"), "pub fn lib() {}\n");
}

fn write_as(h: &mut Harness, b: BufferId, path: &str) {
    let to = h.path(path);
    h.run("write", move |core| async move {
        let asker = core
            .read(|r| ned_core::prompt::Asker::focused(r.editor(), CancelToken::detached()))
            .expect("the editor is free")
            .expect("a frame");
        use ned_core::files::save::{save_as, write_path};
        let destination = write_path(&core, b, asker, to).expect("a destination");
        save_as(&core, b, destination, &CancelToken::detached())
            .await
            .expect("written")
    })
    .expect("finished");
}

#[test]
fn a_file_written_under_another_name_during_the_question_refuses_the_edit() {
    let written = renamed_while(|h, lib| write_as(h, lib, "src/other.rs"));
    let Some((h, ended)) = written else { return };
    assert_untouched(&h, &ended);
    assert_eq!(h.buffer("other.rs"), "pub fn lib() {}\n");
}

#[test]
fn a_file_that_appears_under_a_name_to_create_is_left_alone() {
    let taken = renamed_while(|h, _| {
        h.fixture().write("src/new.rs", "theirs\n").expect("a file");
    });
    let Some((h, ended)) = taken else { return };
    assert!(
        ended.contains("new.rs") && ended.contains("No changes applied"),
        "{ended}"
    );
    assert_eq!(h.fixture().read("src/new.rs").as_deref(), Some("theirs\n"));
    assert_eq!(h.buffer("main.rs"), TEXT);
    assert_eq!(h.buffer("lib.rs"), "pub fn lib() {}\n");
}

#[test]
fn a_skipped_step_must_still_be_a_skip_after_the_question() {
    let Some((mut h, server)) = harness() else { return };
    let main = attach(&mut h, &server, &["--quiet"]);
    let [uri, lib] = ["src/main.rs", "src/lib.rs"].map(|path| uri_of(&h, path));
    let changes = serde_json::json!([
        main_edit(&uri, None),
        {"kind": "create", "uri": lib, "options": {"ignoreIfExists": true}},
    ]);
    let (_, slot) = server_edit(&mut h, main, &changes);
    remove(&h, "src/lib.rs");
    h.keys("M-y");
    let answer = answered(&mut h, &slot);
    assert_eq!(answer["applied"], serde_json::json!(false), "{answer}");
    assert_eq!(answer["failedChange"], 1);
    assert!(!exists(&h, "src/lib.rs"));
    assert_eq!(h.buffer("main.rs"), TEXT);
}

#[test]
fn an_operation_that_fails_at_once_keeps_the_text_edits_before_it() {
    for name in ["main.rs", "new.rs"] {
        let Some((mut h, server, storage)) = observed_server() else {
            return;
        };
        let [edited, taken] = [&*format!("src/{name}"), "src/taken.rs"].map(|path| uri_of(&h, path));
        let mut changes = vec![
            document_edit(&edited, None, &[text_edit(0, 0, 0, "// edited\n")]),
            serde_json::json!({"kind": "create", "uri": taken}),
        ];
        if name == "new.rs" {
            changes.insert(0, serde_json::json!({"kind": "create", "uri": edited}));
        }
        let edit = serde_json::json!({"documentChanges": changes});
        attach_renaming(&mut h, &server, "src/main.rs", &edit);
        rename_symbol(&mut h);
        asked(&mut h);
        storage.refuse_taken.store(true, Ordering::SeqCst);
        h.keys("y");
        let ended = rename_ended(&mut h);
        let (_, done) = ended.split_once("Completed: ").expect("a report");
        assert!(done.contains(name), "{ended}");
        assert!(
            h.buffer(name).starts_with("// edited\n"),
            "{name}: {}",
            h.buffer(name)
        );
    }
}

/// Windows can report a missing path even when a parent is a regular file.
#[test]
fn a_name_below_a_file_refuses_the_edit() {
    for name in ["src/lib.rs/new.rs", "src/lib.rs/sub/new.rs"] {
        let Some((mut h, server, _)) = observed_server() else {
            return;
        };
        let [main, new] = ["src/main.rs", name].map(|path| uri_of(&h, path));
        let edit = serde_json::json!({"documentChanges": [
            document_edit(&main, Some(1), &[text_edit(0, 3, 7, "renamed")]),
            {"kind": "create", "uri": new},
        ]});
        attach_renaming(&mut h, &server, "src/main.rs", &edit);
        rename_symbol(&mut h);
        let ended = rename_ended(&mut h);
        assert!(
            ended.contains("not a directory") && ended.contains("No changes applied"),
            "{ended}"
        );
        assert_eq!(h.buffer("main.rs"), OBSERVED);
    }
}

#[test]
fn a_server_s_own_edit_is_of_the_version_it_names() {
    let Some((mut h, server)) = harness() else { return };
    let b = attach(&mut h, &server, &["--quiet"]);
    h.wait_for(|h| phase(h, b) == Some(ServerPhase::Running), LIMIT)
        .expect("running");
    insert(&mut h, b, 0, "// top\n");
    h.advance(Duration::from_millis(600));
    run_until(&mut h, "the change", |h| stat(h, b, "changed") == 1);
    let main = uri_of(&h, "src/main.rs");
    let ask = |edits: serde_json::Value| serde_json::json!({"method": "workspace/applyEdit", "params": {"edit": {"documentChanges": edits}}});
    let first = ask(serde_json::json!([document_edit(
        &main,
        Some(1),
        &[text_edit(1, 8, 9, "a")]
    )]));
    let answer = request(&mut h, b, "ned-test/ask", first);
    assert_eq!(answer["result"]["applied"], serde_json::json!(true), "{answer}");
    assert_eq!(
        h.buffer("main.rs"),
        format!("// top\n{}", TEXT.replace("let x", "let a"))
    );
    let unsent = ask(serde_json::json!([document_edit(
        &main,
        Some(9),
        &[text_edit(1, 0, 0, "b")]
    )]));
    let answer = request(&mut h, b, "ned-test/ask", unsent);
    assert_eq!(answer["result"]["applied"], serde_json::json!(false), "{answer}");
    assert_eq!(answer["result"]["failedChange"], serde_json::json!(0), "{answer}");
}

#[test]
fn a_file_open_through_a_linked_directory_follows_its_rename() {
    for name in ["src/moved.rs", "linked/moved.rs"] {
        let Some((mut h, server)) = harness() else { return };
        if !ned_platform::test_tools::symlink_or_skip(h.path("src"), h.path("linked")) {
            return;
        }
        let [main, moved, edited] = ["src/main.rs", "src/moved.rs", name].map(|path| uri_of(&h, path));
        let edit = serde_json::json!({"documentChanges": [
            {"kind": "rename", "oldUri": main, "newUri": moved},
            document_edit(&edited, Some(1), &[text_edit(1, 8, 9, "renamed")]),
        ]});
        let b = attach_renaming(&mut h, &server, "linked/main.rs", &edit);
        rename_symbol(&mut h);
        if name == "linked/moved.rs" {
            let ended = rename_ended(&mut h);
            assert!(
                ended.contains("two names for one path") && ended.contains("No changes"),
                "{ended}"
            );
            assert!(exists(&h, "src/main.rs") && !exists(&h, "src/moved.rs"));
            continue;
        }
        asked(&mut h);
        h.keys("y");
        let ended = rename_ended(&mut h);
        assert!(ended.contains("Renamed"), "{ended}");
        assert_eq!(h.buffer("moved.rs"), TEXT.replace("let x", "let renamed"));
        let to = h.path("src/moved.rs");
        assert_eq!(h.update(|cx| cx.editor().buffers.visiting(&to)), Some(b));
    }
}

/// The server read `notes.txt` from disk, so a disk change invalidates its offsets even before reload.
#[test]
fn a_file_reloaded_during_the_question_refuses_the_edit() {
    for reload in [true, false] {
        let Some((mut h, server)) = harness() else { return };
        h.fixture().write("notes.txt", "name here\n").expect("a file");
        let [main, notes, new] = ["src/main.rs", "notes.txt", "src/new.rs"].map(|path| uri_of(&h, path));
        let edit = serde_json::json!({"documentChanges": [
            document_edit(&main, Some(1), &[text_edit(1, 8, 9, "renamed")]),
            document_edit(&notes, None, &[text_edit(0, 0, 4, "renamed")]),
            {"kind": "create", "uri": new},
        ]});
        let notes = visit(&mut h, "notes.txt");
        attach_renaming(&mut h, &server, "src/main.rs", &edit);
        rename_symbol(&mut h);
        asked(&mut h);
        h.fixture().write("notes.txt", "other text\n").expect("written");
        if reload {
            h.run("check", move |core| async move {
                ned_core::files::sync::check(&core, notes).await.expect("checked")
            });
            assert_eq!(h.buffer("notes.txt"), "other text\n");
        }
        h.keys("y");
        let ended = rename_ended(&mut h);
        assert_untouched(&h, &ended);
        let text = h.buffer("notes.txt");
        assert!(
            text == "other text\n" || (!reload && text == "name here\n"),
            "{text}"
        );
    }
}

#[test]
fn a_changed_rename_source_refuses_the_other_text_edits_too() {
    let Some((mut h, server)) = harness() else { return };
    h.fixture().write("notes.txt", "name here\n").expect("a file");
    let [main, notes, new] = ["src/main.rs", "notes.txt", "src/new.rs"].map(|path| uri_of(&h, path));
    let edit = serde_json::json!({"documentChanges": [
        document_edit(&main, Some(1), &[text_edit(1, 8, 9, "renamed")]),
        {"kind":"rename", "oldUri":notes, "newUri":new},
    ]});
    attach_renaming(&mut h, &server, "src/main.rs", &edit);
    rename_symbol(&mut h);
    asked(&mut h);
    h.fixture().write("notes.txt", "other text\n").expect("written");
    h.keys("y");
    let ended = rename_ended(&mut h);
    assert_untouched(&h, &ended);
    assert_eq!(h.fixture().read("notes.txt").as_deref(), Some("other text\n"));
}

#[test]
fn a_file_replaced_while_waiting_for_rename_cannot_be_deleted_or_moved() {
    for delete in [true, false] {
        let Some((mut h, server)) = harness() else { return };
        h.fixture().write("notes.txt", "original\n").unwrap();
        let [main, notes, new] = ["src/main.rs", "notes.txt", "src/new.rs"].map(|path| uri_of(&h, path));
        let operation = if delete {
            serde_json::json!({"kind": "delete", "uri": notes})
        } else {
            serde_json::json!({"kind": "rename", "oldUri": notes, "newUri": new})
        };
        let edit = serde_json::json!({"documentChanges": [main_edit(&main, Some(1)), operation]});
        let hold = format!("textDocument/rename={}", h.path("release").display());
        let answer = format!("textDocument/rename={edit}");
        let buffer = attach(
            &mut h,
            &server,
            &[
                "--quiet",
                "--log-requests",
                "--capability",
                "renameProvider=true",
                "--answer",
                &answer,
                "--hold",
                &hold,
            ],
        );
        assert_eq!(served(&mut h, buffer).as_deref(), Some(TEXT));
        on_x(&mut h);
        rename_symbol(&mut h);
        run_until(&mut h, "the pending rename", |h| {
            !requests_for(h, buffer, "textDocument/rename").is_empty()
        });
        remove(&h, "notes.txt");
        h.fixture().write("notes.txt", "replacement\n").unwrap();
        // Keep the write distinguishable even on a coarse filesystem clock.
        ned_platform::test_tools::set_modified(&h.path("notes.txt"), std::time::SystemTime::now()).unwrap();
        h.fixture().write("release", "").unwrap();
        let ended = rename_ended(&mut h);
        assert!(ended.contains("notes.txt"), "{ended}");
        assert_untouched(&h, &ended);
        assert_eq!(h.fixture().read("notes.txt").as_deref(), Some("replacement\n"));
    }
}

#[test]
fn a_rename_can_expand_a_long_dollar_identifier_in_an_unopened_file() {
    let Some((mut h, server)) = harness() else { return };
    let name = format!("${}$", "value".repeat(60));
    let end = name.len() as u32;
    h.fixture().write("src/name.ts", &name).expect("a file");
    h.fixture()
        .write(
            "src/closed.ts",
            &format!("import {{ {name} }} from './name';\n{name}();\nconst obj = {{{name}}};"),
        )
        .expect("a file");
    let [main, closed] = ["src/name.ts", "src/closed.ts"].map(|path| uri_of(&h, path));
    let alias = format!("{name} as $total");
    let property = format!("{name}: $total");
    let edit = serde_json::json!({"changes": {
        main.as_str(): [text_edit(0, 0, end, "$total")],
        closed.as_str(): [
            text_edit(0, 9, 9 + end, &alias),
            text_edit(1, 0, end, "$total"),
            text_edit(2, 13, 13 + end, &property)
        ]
    }});
    attach_renaming(&mut h, &server, "src/name.ts", &edit);
    run(&mut h, "lsp.rename");
    h.type_text("$total").keys("RET");
    asked(&mut h);
    h.keys("y");
    let ended = rename_ended(&mut h);
    assert!(ended.contains("Renamed"), "{ended}");
    assert_eq!(
        h.buffer("closed.ts"),
        format!("import {{ {alias} }} from './name';\n$total();\nconst obj = {{{property}}};")
    );
}

#[test]
fn a_stale_rename_range_in_an_unopened_file_refuses_the_whole_edit() {
    for (current, replacement) in [("y", "renamed"), ("x.Other", "renamed.Alpha"), ("x", "wrong")] {
        let Some((mut h, server)) = harness() else { return };
        h.fixture().write("src/closed.rs", current).expect("a file");
        let [main, closed] = ["src/main.rs", "src/closed.rs"].map(|path| uri_of(&h, path));
        let edit = serde_json::json!({"documentChanges": [
            main_edit(&main, Some(1)),
            document_edit(&closed, None, &[text_edit(0, 0, current.len() as u32, replacement)]),
        ]});
        attach_renaming(&mut h, &server, "src/main.rs", &edit);
        on_x(&mut h);
        rename_symbol(&mut h);
        asked(&mut h);
        h.keys("y");
        let ended = rename_ended(&mut h);
        assert!(
            ended.contains("closed.rs") && ended.contains("No changes applied"),
            "{ended}"
        );
        assert_eq!(h.buffer("main.rs"), TEXT);
        assert_eq!(h.buffer("closed.rs"), current);
    }
}

#[test]
fn a_closed_file_that_changed_during_the_question_refuses_the_edit() {
    for removed in [false, true] {
        let Some((mut h, server)) = harness() else { return };
        h.fixture().write("src/closed.rs", "let x;\n").expect("a file");
        let [main, closed] = ["src/main.rs", "src/closed.rs"].map(|path| uri_of(&h, path));
        let edit = serde_json::json!({"documentChanges": [
            document_edit(&main, Some(1), &[text_edit(1, 8, 9, "renamed")]),
            document_edit(&closed, None, &[text_edit(0, 4, 5, "renamed")]),
        ]});
        attach_renaming(&mut h, &server, "src/main.rs", &edit);
        rename_symbol(&mut h);
        asked(&mut h);
        remove(&h, "src/closed.rs");
        if !removed {
            h.fixture()
                .write("src/closed.rs", "// a line above\nlet x;\n")
                .expect("written");
        }
        h.keys("y");
        let ended = rename_ended(&mut h);
        assert_untouched(&h, &ended);
        let modified = h.update(|cx| {
            let buffers = &cx.editor().buffers;
            let closed = buffers.by_name("closed.rs").and_then(|b| buffers.get(b));
            closed.is_some_and(|b| b.modified())
        });
        assert!(!modified);
        assert_eq!(exists(&h, "src/closed.rs"), !removed);
    }
}

/// The metadata check sees the original file, but the read gets its replacement.
#[test]
fn a_file_replaced_while_it_is_opened_refuses_the_edit() {
    let Some((mut h, server, storage)) = observed_server() else {
        return;
    };
    h.fixture().write("src/closed.rs", "let x;\n").expect("a file");
    let [main, closed] = ["src/main.rs", "src/closed.rs"].map(|path| uri_of(&h, path));
    let edit = serde_json::json!({"documentChanges": [
        document_edit(&main, Some(1), &[text_edit(0, 3, 7, "renamed")]),
        document_edit(&closed, None, &[text_edit(0, 4, 5, "renamed")]),
    ]});
    attach_renaming(&mut h, &server, "src/main.rs", &edit);
    rename_symbol(&mut h);
    asked(&mut h);
    *storage.swap.lock() = Some("// above\nlet x;\n");
    h.keys("y");
    let ended = rename_ended(&mut h);
    assert!(
        ended.contains("closed.rs") && ended.contains("No changes applied"),
        "{ended}"
    );
    assert_eq!(h.buffer("main.rs"), OBSERVED);
    assert_eq!(
        open_at(&mut h, "src/closed.rs").as_deref(),
        Some("// above\nlet x;\n")
    );
}

#[test]
fn a_file_replaced_or_removed_while_it_is_first_read_refuses_the_edit() {
    for by in ["// above\nlet x;\n", ""] {
        let Some((mut h, server, storage)) = observed_server() else {
            return;
        };
        h.fixture().write("src/closed.rs", "let x;\n").expect("a file");
        let [main, closed] = ["src/main.rs", "src/closed.rs"].map(|path| uri_of(&h, path));
        let edit = serde_json::json!({"documentChanges": [
            document_edit(&main, Some(1), &[text_edit(0, 3, 7, "renamed")]),
            document_edit(&closed, None, &[text_edit(0, 0, 0, "renamed")]),
        ]});
        attach_renaming(&mut h, &server, "src/main.rs", &edit);
        *storage.swap.lock() = Some(by);
        rename_symbol(&mut h);
        let ended = rename_ended(&mut h);
        assert!(
            ended.contains("closed.rs") && ended.contains("No changes applied"),
            "{ended}"
        );
        assert_eq!(h.buffer("main.rs"), OBSERVED);
    }
}

/// The queued edit refers to the disk contents before the file became a server document.
#[test]
fn a_file_opened_while_its_edit_waits_is_edited_only_as_the_server_read_it() {
    for (typed, saved) in [(false, false), (true, false), (true, true)] {
        let Some((mut h, server)) = harness() else { return };
        h.fixture().write("src/closed.rs", "let x;\n").expect("a file");
        let main = attach(&mut h, &server, &["--quiet"]);
        let new = uri_of(&h, "src/new.rs");
        let (_, first) = server_edit(&mut h, main, &serde_json::json!([{"kind": "create", "uri": new}]));
        let edit = document_edit(&uri_of(&h, "src/closed.rs"), None, &[text_edit(0, 0, 3, "const")]);
        let second = waiting_edit(&mut h, main, &serde_json::json!([edit]));
        let path = h.path("src/closed.rs");
        let closed = h
            .run("open", move |core| async move {
                ned_core::files::visit::find_noselect(&core, &path, &CancelToken::detached()).await
            })
            .expect("finished")
            .expect("opened");
        h.wait_for(|h| attached(h, closed), LIMIT).expect("attached");
        if typed {
            insert(&mut h, closed, 0, "new line\n");
            h.advance(Duration::from_millis(600));
            run_until(&mut h, "the change", |h| stat(h, closed, "changed") == 1);
        }
        if saved {
            h.run("save", move |core| async move {
                ned_core::files::save::save(&core, closed, &CancelToken::detached())
                    .await
                    .expect("saved");
            })
            .expect("finished");
        }
        h.keys("M-y");
        assert_eq!(answered(&mut h, &first)["applied"], serde_json::json!(true));
        if !saved {
            // Opening the file while queued cannot waive confirmation.
            asked_by_server(&mut h);
            h.keys("M-y");
        }
        let answer = answered(&mut h, &second);
        assert_eq!(answer["applied"], serde_json::json!(!typed), "{answer}");
        let expected = if typed { "new line\nlet x;\n" } else { "const x;\n" };
        assert_eq!(h.buffer("closed.rs"), expected);
    }
}

/// Reopening a document can reuse version numbers for different text.
#[test]
fn an_edit_of_a_document_closed_since_the_server_was_asked_is_refused() {
    for (version, reopened) in [(Some(1), true), (None, true), (None, false)] {
        let Some((mut h, server)) = harness() else { return };
        let main = attach(&mut h, &server, &["--quiet"]);
        let lib = show_attached(&mut h, "src/lib.rs");
        let new = uri_of(&h, "src/new.rs");
        let (_, first) = server_edit(&mut h, main, &serde_json::json!([{"kind": "create", "uri": new}]));
        let edit = document_edit(
            &uri_of(&h, "src/lib.rs"),
            version,
            &[text_edit(0, 7, 10, "renamed")],
        );
        let second = waiting_edit(&mut h, main, &serde_json::json!([edit]));
        h.update(|cx| cx.editor().kill_buffer(lib));
        h.fixture()
            .write("src/lib.rs", "// a new line\npub fn lib() {}\n")
            .expect("written");
        if reopened {
            let path = h.path("src/lib.rs");
            let lib = h
                .run("open", move |core| async move {
                    ned_core::files::visit::find_noselect(&core, &path, &CancelToken::detached()).await
                })
                .expect("finished")
                .expect("opened");
            h.wait_for(|h| attached(h, lib), LIMIT).expect("attached");
        }
        h.keys("M-y");
        assert_eq!(answered(&mut h, &first)["applied"], serde_json::json!(true));
        let answer = answered(&mut h, &second);
        assert_eq!(answer["applied"], serde_json::json!(false), "{answer}");
        if reopened {
            assert_eq!(h.buffer("lib.rs"), "// a new line\npub fn lib() {}\n");
        }
    }
}

/// The server couldn't have seen version 2 when it sent the edit.
#[test]
fn a_version_sent_while_the_edit_waits_is_refused() {
    let Some((mut h, server)) = harness() else { return };
    let main = attach(&mut h, &server, &["--quiet"]);
    h.wait_for(|h| phase(h, main) == Some(ServerPhase::Running), LIMIT)
        .expect("running");
    let [uri, new] = ["src/main.rs", "src/new.rs"].map(|path| uri_of(&h, path));
    let (_, first) = server_edit(&mut h, main, &serde_json::json!([{"kind": "create", "uri": new}]));
    let edit = document_edit(&uri, Some(2), &[text_edit(1, 8, 9, "renamed")]);
    let second = waiting_edit(&mut h, main, &serde_json::json!([edit]));
    insert(&mut h, main, 0, "// typed\n");
    h.advance(Duration::from_millis(600));
    run_until(&mut h, "the change", |h| stat(h, main, "changed") == 1);
    h.keys("M-y");
    assert_eq!(answered(&mut h, &first)["applied"], serde_json::json!(true));
    let answer = answered(&mut h, &second);
    assert_eq!(answer["applied"], serde_json::json!(false), "{answer}");
    let reason = answer["failureReason"].to_string();
    assert!(reason.contains("another version"), "{reason}");
    assert_eq!(h.buffer("main.rs"), format!("// typed\n{TEXT}"));
}

#[test]
fn a_second_edit_waits_for_the_first() {
    let Some((mut h, server)) = harness() else { return };
    let b = attach(&mut h, &server, &["--quiet"]);
    let [main, new] = ["src/main.rs", "src/new.rs"].map(|path| uri_of(&h, path));
    let changes = serde_json::json!([
        {"kind": "create", "uri": new},
        document_edit(&main, None, &[text_edit(1, 8, 9, "first")]),
    ]);
    let (_, first) = server_edit(&mut h, b, &changes);
    let edit = document_edit(&main, None, &[text_edit(0, 3, 7, "second")]);
    let second = waiting_edit(&mut h, b, &serde_json::json!([edit]));
    assert_eq!(h.buffer("main.rs"), TEXT, "it waits");
    h.keys("M-y");
    for slot in [first, second] {
        let answer = answered(&mut h, &slot);
        assert_eq!(answer["applied"], serde_json::json!(true), "{answer}");
    }
    assert_eq!(h.buffer("main.rs"), "fn second() {\n    let first = 1;\n}\n");
}

fn apply_edit(changes: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "method": "workspace/applyEdit",
        "params": {"edit": {"documentChanges": changes}}
    })
}

fn provider_calls(h: &Harness) -> usize {
    h.core()
        .live_tasks()
        .iter()
        .filter(|(name, _)| name.as_ref() == "call:provider")
        .count()
}

/// Wait until the editor has the next request, even if the first caller already gave up.
fn waiting_edit(h: &mut Harness, b: BufferId, changes: &serde_json::Value) -> Slot {
    let earlier = provider_calls(h);
    let slot = request_later(h, b, "ned-test/ask", apply_edit(changes));
    h.wait_for(|h| provider_calls(h) > earlier, LIMIT)
        .expect("the second edit reached the editor");
    h.settle();
    assert!(slot.borrow().is_none(), "it waits");
    slot
}

fn asked_by_server(h: &mut Harness) {
    // The last edit must settle, then the displayed question needs its own quiet interval.
    h.advance(REST);
    asked(h);
    h.advance(REST);
}

fn server_edit(h: &mut Harness, b: BufferId, changes: &serde_json::Value) -> (CancelToken, Slot) {
    lua(h, "ned.opt.lsp.request_timeout_ms = 3600000");
    let cancel = CancelToken::detached();
    let slot = request_until(h, b, "ned-test/ask", apply_edit(changes), cancel.clone());
    asked_by_server(h);
    (cancel, slot)
}

fn answered(h: &mut Harness, slot: &Slot) -> serde_json::Value {
    h.wait_for(|_| slot.borrow().is_some(), LIMIT).expect("an answer");
    h.settle();
    let mut answer = slot.take().expect("an answer").expect("a result");
    answer["result"].take()
}

#[test]
fn a_server_create_preserves_an_encoding_chosen_in_an_empty_buffer() {
    for during_create in [false, true] {
        let Some((mut h, server, storage)) = observed_server() else {
            return;
        };
        let main = attach(&mut h, &server, &["--quiet"]);
        lua(&mut h, "ned.opt.file.auto_revert = false");
        let new = show(&mut h, "src/new.txt");
        show(&mut h, "src/main.rs");
        let changes = serde_json::json!([{"kind": "create", "uri": uri_of(&h, "src/new.txt")}]);
        let (_, slot) = server_edit(&mut h, main, &changes);
        if during_create {
            storage.hold_operation.store(true, Ordering::SeqCst);
            h.keys("M-y");
            storage.wait(&mut h);
        }
        h.run("choose encoding", move |core| async move {
            ned_core::files::encoding::set_encoding(&core, new, "utf-16le", &CancelToken::detached()).await
        })
        .expect("finished")
        .expect("chosen");
        if during_create {
            storage.release.notify_one();
        } else {
            h.keys("M-y");
        }
        let answer = answered(&mut h, &slot);
        assert_eq!(answer["applied"], during_create, "{answer}");
        assert_eq!(exists(&h, "src/new.txt"), during_create);
        h.update(|cx| {
            let b = cx.editor().buffers.get(new).expect("the new file is open");
            assert!(!b.modified() && b.unsaved_file());
            assert_eq!(b.meta().encoding.name(), "UTF-16LE");
            assert!(b.meta().bom);
        });
    }
}

/// The save starts after the disk move while the buffer still has the old path.
#[test]
fn a_save_during_a_server_s_rename_never_brings_the_old_name_back() {
    for (from, to, file) in [
        ("src/main.rs", "src/moved.rs", "src/moved.rs"),
        ("src", "moved", "moved/main.rs"),
    ] {
        let Some((mut h, server, storage)) = observed_server() else {
            return;
        };
        let b = attach(&mut h, &server, &["--quiet"]);
        let [main, from_uri, to_uri] = ["src/main.rs", from, to].map(|path| uri_of(&h, path));
        let changes = serde_json::json!([
            document_edit(&main, Some(1), &[text_edit(0, 3, 7, "renamed")]),
            {"kind": "rename", "oldUri": from_uri, "newUri": to_uri},
        ]);
        let (_, slot) = server_edit(&mut h, b, &changes);
        storage.hold_operation.store(true, Ordering::SeqCst);
        h.keys("M-y");
        storage.wait(&mut h);
        assert!(exists(&h, file), "the disk has moved it");
        h.keys("C-x C-s");
        h.settle();
        assert!(!exists(&h, from), "the save waits");
        storage.release.notify_one();
        let answer = answered(&mut h, &slot);
        assert_eq!(answer["applied"], serde_json::json!(true), "{answer}");
        h.wait_for(|h| logged(h, "changed meanwhile"), LIMIT)
            .unwrap_or_else(|_| panic!("the save did not end: {}", h.screen()));
        assert!(!exists(&h, from));
        assert_eq!(h.fixture().read(file).as_deref(), Some(OBSERVED));
        let edited = OBSERVED.replace("fn main", "fn renamed");
        assert_eq!(open_at(&mut h, file).as_deref(), Some(&*edited));
    }
}

#[test]
fn a_file_written_into_a_renamed_directory_s_old_place_stays_there() {
    let Some((mut h, server, storage)) = observed_server() else {
        return;
    };
    for (path, text) in [
        ("old/open.txt", "open\n"),
        ("old/a.txt", "a\n"),
        ("notes.txt", "notes\n"),
    ] {
        h.fixture().write(path, text).expect("a file");
    }
    let main = attach(&mut h, &server, &["--quiet"]);
    let [open, notes] = ["old/open.txt", "notes.txt"].map(|path| show(&mut h, path));
    let [old, new] = ["old", "new"].map(|path| uri_of(&h, path));
    let changes = serde_json::json!([{"kind": "rename", "oldUri": old, "newUri": new}]);
    let (_, slot) = server_edit(&mut h, main, &changes);
    storage.hold_operation.store(true, Ordering::SeqCst);
    h.keys("M-y");
    storage.wait(&mut h);
    write_as(&mut h, notes, "old/a.txt");
    storage.release.notify_one();
    let answer = answered(&mut h, &slot);
    assert_eq!(answer["applied"], serde_json::json!(true), "{answer}");
    let [followed, written] = ["new/open.txt", "old/a.txt"].map(|path| h.path(path));
    let visiting = |h: &mut Harness, path: &Path| h.update(|cx| cx.editor().buffers.visiting(path));
    assert_eq!(visiting(&mut h, &followed), Some(open));
    assert_eq!(visiting(&mut h, &written), Some(notes));
    assert_eq!(h.fixture().read("old/a.txt").as_deref(), Some("notes\n"));
    assert_eq!(h.fixture().read("new/a.txt").as_deref(), Some("a\n"));
}

#[test]
fn a_directory_in_another_case_takes_its_open_files_along() {
    for typed in [false, true] {
        let Some((mut h, server, storage)) = observed_server() else {
            return;
        };
        h.fixture().write("old/sub/a.txt", "a\n").expect("a file");
        let main = attach(&mut h, &server, &["--quiet"]);
        let a = show(&mut h, "old/sub/a.txt");
        storage.ignore_case.store(true, Ordering::SeqCst);
        let [main_uri, old, new] = ["src/main.rs", "Old", "new"].map(|path| uri_of(&h, path));
        let changes = serde_json::json!([
            document_edit(&main_uri, None, &[text_edit(0, 3, 7, "renamed")]),
            {"kind": "rename", "oldUri": old, "newUri": new},
        ]);
        if typed {
            insert(&mut h, a, 0, "typed ");
            let slot = request_later(&mut h, main, "ned-test/ask", apply_edit(&changes));
            let answer = answered(&mut h, &slot);
            let reason = answer["failureReason"].to_string();
            assert!(reason.contains("has unsaved changes"), "{reason}");
            assert_eq!(h.buffer("main.rs"), OBSERVED);
            assert!(exists(&h, "old/sub/a.txt"));
            continue;
        }
        let (_, slot) = server_edit(&mut h, main, &changes);
        h.keys("M-y");
        let answer = answered(&mut h, &slot);
        assert_eq!(answer["applied"], serde_json::json!(true), "{answer}");
        let to = h.path("new/sub/a.txt");
        assert_eq!(h.update(|cx| cx.editor().buffers.visiting(&to)), Some(a));
        assert!(exists(&h, "new/sub/a.txt"));
    }
}

#[test]
fn a_file_written_under_another_name_during_a_server_s_rename_stays_there() {
    let Some((mut h, server, storage)) = observed_server() else {
        return;
    };
    let b = attach(&mut h, &server, &["--quiet"]);
    let [main, moved] = ["src/main.rs", "src/moved.rs"].map(|path| uri_of(&h, path));
    let changes = serde_json::json!([{"kind": "rename", "oldUri": main, "newUri": moved}]);
    let (_, slot) = server_edit(&mut h, b, &changes);
    storage.hold_operation.store(true, Ordering::SeqCst);
    h.keys("M-y");
    storage.wait(&mut h);
    insert(&mut h, b, 0, "typed ");
    write_as(&mut h, b, "src/third.rs");
    storage.release.notify_one();
    let answer = answered(&mut h, &slot);
    assert_eq!(answer["applied"], serde_json::json!(true), "{answer}");
    let third = h.path("src/third.rs");
    assert_eq!(h.update(|cx| cx.editor().buffers.visiting(&third)), Some(b));
    assert_eq!(h.buffer("third.rs"), format!("typed {OBSERVED}"));
    assert_eq!(h.fixture().read("src/moved.rs").as_deref(), Some(OBSERVED));
}

#[test]
fn a_rename_the_server_gives_up_on_takes_its_buffer_along() {
    let Some((mut h, server, storage)) = observed_server() else {
        return;
    };
    let b = attach(&mut h, &server, &["--quiet"]);
    let [main, moved] = ["src/main.rs", "src/moved.rs"].map(|path| uri_of(&h, path));
    let changes = serde_json::json!([{"kind": "rename", "oldUri": main, "newUri": moved}]);
    let (cancel, slot) = server_edit(&mut h, b, &changes);
    storage.hold_operation.store(true, Ordering::SeqCst);
    h.keys("M-y");
    storage.wait(&mut h);
    cancel.cancel();
    h.wait_for(|_| slot.borrow().is_some(), LIMIT).expect("given up");
    h.wait_for(|h| provider_calls(h) == 0, LIMIT)
        .expect("cancelled by the server");
    insert(&mut h, b, 0, "typed ");
    show(&mut h, "src/main.rs");
    h.keys("C-x C-s");
    h.settle();
    assert!(!exists(&h, "src/main.rs"), "the save waits");
    storage.release.notify_one();
    let to = h.path("src/moved.rs");
    run_until(&mut h, "the buffer to follow", |h| {
        h.update(|cx| cx.editor().buffers.visiting(&to)) == Some(b)
    });
    h.settle();
    assert!(!exists(&h, "src/main.rs"));
}

/// Even after cancellation, the buffer must follow the move before another edit reuses its old name.
#[test]
fn an_edit_given_up_keeps_its_turn_until_its_buffer_followed() {
    let Some((mut h, server, storage)) = observed_server() else {
        return;
    };
    let b = attach(&mut h, &server, &["--quiet"]);
    let [main, moved] = ["src/main.rs", "src/moved.rs"].map(|path| uri_of(&h, path));
    let changes = serde_json::json!([{"kind": "rename", "oldUri": main, "newUri": moved}]);
    let (cancel, slot) = server_edit(&mut h, b, &changes);
    storage.hold_operation.store(true, Ordering::SeqCst);
    h.keys("M-y");
    storage.wait(&mut h);
    cancel.cancel();
    h.wait_for(|_| slot.borrow().is_some(), LIMIT).expect("given up");
    h.wait_for(|h| provider_calls(h) == 0, LIMIT)
        .expect("cancelled by the server");
    let again = serde_json::json!([
        {"kind": "create", "uri": main},
        document_edit(&main, None, &[text_edit(0, 0, 0, "// second\n")]),
    ]);
    let second = waiting_edit(&mut h, b, &again);
    assert!(!h.screen().contains("The server wants to:"), "{}", h.screen());
    storage.release.notify_one();
    asked_by_server(&mut h);
    h.keys("M-y");
    let answer = answered(&mut h, &second);
    assert_eq!(answer["applied"], serde_json::json!(true), "{answer}");
    let to = h.path("src/moved.rs");
    assert_eq!(h.update(|cx| cx.editor().buffers.visiting(&to)), Some(b));
    assert_eq!(open_at(&mut h, "src/moved.rs").as_deref(), Some(OBSERVED));
    assert_eq!(open_at(&mut h, "src/main.rs").as_deref(), Some("// second\n"));
}

/// Confirmation covers only the original file, even if it is replaced while deletion waits for a worker.
#[test]
fn a_delete_leaves_what_took_the_file_s_place() {
    for (there, late) in [
        ("src/old", false),
        ("src/old/kept.txt", false),
        ("src/old", true),
        ("src/old/kept.txt", true),
    ] {
        let Some((mut h, server, storage)) = observed_server() else {
            return;
        };
        h.fixture().write("src/old", "old\n").expect("a file");
        let main = attach(&mut h, &server, &["--quiet"]);
        let changes = serde_json::json!([
            {"kind": "delete", "uri": uri_of(&h, "src/old"), "options": {"recursive": true}},
        ]);
        let (_, slot) = server_edit(&mut h, main, &changes);
        if late {
            storage.hold_operation.store(true, Ordering::SeqCst);
            h.keys("M-y");
            storage.wait(&mut h);
        }
        remove(&h, "src/old");
        h.fixture().write(there, "written since\n").expect("written");
        if late {
            storage.release.notify_one();
        } else {
            h.keys("M-y");
        }
        let answer = answered(&mut h, &slot);
        assert_eq!(answer["applied"], serde_json::json!(false), "{there}: {answer}");
        assert_eq!(
            h.fixture().read(there).as_deref(),
            Some("written since\n"),
            "{late}"
        );
    }
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "the test thread checks the private fixture while removal is paused"
)]
fn a_rewrite_after_the_last_read_stops_a_server_delete_even_with_the_same_mtime() {
    let Some((mut h, server, storage)) = observed_server() else {
        return;
    };
    let main = attach(&mut h, &server, &["--quiet"]);
    let path = h.path("src/old");
    let stat = || ned_platform::fs::local::stat_of(&path.metadata().unwrap());
    h.fixture().write("src/old", "old\n").unwrap();
    let before = stat();
    if before.entry_time.is_none() {
        return;
    }
    let changes = serde_json::json!([{"kind": "delete", "uri": uri_of(&h, "src/old")}]);
    let (_, slot) = server_edit(&mut h, main, &changes);
    storage.hold_operation.store(true, Ordering::SeqCst);
    h.keys("M-y");
    storage.wait(&mut h);
    h.fixture().write("src/old", "new\n").unwrap();
    run_until(&mut h, "a distinct status change time", |_| {
        ned_platform::test_tools::set_modified(&path, before.mtime.unwrap()).unwrap();
        stat().entry_time != before.entry_time
    });
    assert!(
        stat().is_unchanged(&before),
        "only the status change time gives it away"
    );
    storage.release.notify_one();
    let answer = answered(&mut h, &slot);
    assert_eq!(answer["applied"], false, "{answer}");
    assert_eq!(h.fixture().read("src/old").as_deref(), Some("new\n"));
}

#[test]
fn a_server_can_rename_one_hard_link_and_delete_the_others() {
    let Some((mut h, server, _)) = observed_server() else {
        return;
    };
    let main = attach(&mut h, &server, &["--quiet"]);
    h.fixture().write("src/first", "kept\n").unwrap();
    for other in ["src/second", "src/third"] {
        ned_platform::fs::ops::hard_link(&h.path("src/first"), &h.path(other)).unwrap();
    }
    let uri = |name| uri_of(&h, name);
    let changes = serde_json::json!([
        {"kind": "rename", "oldUri": uri("src/first"), "newUri": uri("src/moved")},
        {"kind": "delete", "uri": uri("src/second")},
        {"kind": "delete", "uri": uri("src/third")},
    ]);
    let (_, slot) = server_edit(&mut h, main, &changes);
    h.keys("M-y");
    let answer = answered(&mut h, &slot);
    assert_eq!(answer["applied"], true, "{answer}");
    for name in ["src/first", "src/second", "src/third"] {
        assert!(!exists(&h, name), "{name}");
    }
    assert_eq!(h.fixture().read("src/moved").as_deref(), Some("kept\n"));
}

#[test]
fn an_edit_in_a_renamed_directory_is_of_the_text_the_server_had() {
    let Some((mut h, server)) = harness() else { return };
    one_project(&h);
    h.fixture().write("old/a.rs", "let x;\n").expect("a file");
    let b = attach_file(&mut h, &server, &["--quiet"], "old/a.rs");
    h.wait_for(|h| phase(h, b) == Some(ServerPhase::Running), LIMIT)
        .expect("running");
    let [old, new, a, made] = ["old", "new", "new/a.rs", "made.rs"].map(|path| uri_of(&h, path));
    let first = serde_json::json!([{"kind": "create", "uri": made}]);
    let (_, first) = server_edit(&mut h, b, &first);
    let changes = serde_json::json!([
        {"kind": "rename", "oldUri": old, "newUri": new},
        document_edit(&a, None, &[text_edit(0, 0, 3, "const")]),
    ]);
    let second = waiting_edit(&mut h, b, &changes);
    insert(&mut h, b, 0, "// top\n");
    h.run("save", move |core| async move {
        let cancel = CancelToken::detached();
        ned_core::files::save::save(&core, b, &cancel)
            .await
            .expect("saved")
    })
    .expect("finished");
    h.keys("M-y");
    assert_eq!(answered(&mut h, &first)["applied"], serde_json::json!(true));
    asked_by_server(&mut h);
    h.keys("M-y");
    let answer = answered(&mut h, &second);
    assert_eq!(answer["applied"], serde_json::json!(true), "{answer}");
    assert_eq!(open_at(&mut h, "new/a.rs").as_deref(), Some("// top\nconst x;\n"));
}

#[test]
fn a_save_during_a_server_s_delete_does_not_bring_the_file_back() {
    let Some((mut h, server, storage)) = observed_server() else {
        return;
    };
    let b = attach(&mut h, &server, &["--quiet"]);
    let changes = serde_json::json!([{"kind": "delete", "uri": uri_of(&h, "src/main.rs")}]);
    let (_, slot) = server_edit(&mut h, b, &changes);
    insert(&mut h, b, 0, "typed ");
    storage.hold_operation.store(true, Ordering::SeqCst);
    h.keys("M-y");
    storage.wait(&mut h);
    h.keys("C-x C-s");
    h.settle();
    assert_eq!(
        h.fixture().read("src/main.rs").as_deref(),
        Some(OBSERVED),
        "the save waits"
    );
    storage.release.notify_one();
    let answer = answered(&mut h, &slot);
    assert_eq!(answer["applied"], serde_json::json!(true), "{answer}");
    h.wait_for(|h| logged(h, "changed on disk"), LIMIT)
        .unwrap_or_else(|_| panic!("the save did not end: {}", h.screen()));
    assert!(!exists(&h, "src/main.rs"));
    assert_eq!(h.buffer("main.rs"), format!("typed {OBSERVED}"));
}

const SAVE_TEXT: &str = r#"textDocumentSync={"openClose":true,"change":2,"save":{"includeText":true}}"#;

#[test]
fn typing_during_save_as_reopens_the_document_even_without_a_saved_revision() {
    let Some((mut h, server, storage)) = observed_server() else {
        return;
    };
    init_lua(
        &mut h,
        r#"ned.on("buffer.pre_save", function(ev) ev.buffer:insert(0, "// staged\n") end)"#,
    );
    let b = attach_file(
        &mut h,
        &server,
        &["--quiet", "--capability", SAVE_TEXT],
        "src/lib.rs",
    );
    let original = served(&mut h, b).expect("the server opened the source");
    let to = h.path("src/copy.rs");
    let uri = ned_lsp::Uri::from_file_path(&to).unwrap();
    storage.pause();
    h.keys("C-x C-w").type_text(&to.to_string_lossy()).keys("RET");
    storage.wait(&mut h);
    insert(&mut h, b, 0, "// typed\n");
    storage.release.notify_one();
    h.wait_for(
        |h| {
            h.core()
                .read(|r| server_for(r.editor(), b).is_some_and(|s| s.is_open(&uri)))
                .unwrap()
        },
        LIMIT,
    )
    .expect("opened under the saved name");
    assert_eq!(
        h.fixture().read("src/copy.rs"),
        Some(format!("// staged\n{original}"))
    );
    assert_eq!(served(&mut h, b), Some(format!("// typed\n{original}")));
    assert_eq!(stat(&mut h, b, "saved"), 0);
}

#[test]
fn a_slow_save_tells_the_server_the_text_it_wrote() {
    let Some((mut h, server, storage)) = observed_server() else {
        return;
    };
    let b = attach(&mut h, &server, &["--quiet", "--capability", SAVE_TEXT]);
    assert_eq!(stat(&mut h, b, "saved"), 0);
    insert(&mut h, b, 0, "TODO\nnote  \n");
    storage.pause();
    h.keys("C-x C-s");
    storage.wait(&mut h);
    insert(&mut h, b, 0, "TODO\n");
    storage.release.notify_one();
    run_until(&mut h, "didSave", |h| stat(h, b, "saved") == 1);
    let stats = request(&mut h, b, "ned-test/stats", serde_json::Value::Null);
    assert_eq!(stats["saved_text"], format!("TODO\nnote\n{OBSERVED}"));
    assert_eq!(h.buffer("main.rs"), format!("TODO\nTODO\nnote  \n{OBSERVED}"));
    h.update(|cx| {
        use ned_core::list::line_targets::{disk_versions, mapped_line};
        let ed = cx.editor();
        let disk = disk_versions(ed);
        let (version, text) = &disk[&b];
        let source = ed.buffers.get(b).unwrap();
        assert!(source.modified());
        assert_eq!(mapped_line(source, *version, text, 1), Some(2));
        assert_eq!(mapped_line(source, *version, text, 3), Some(4));
    });
}

#[test]
fn a_cleaned_save_is_not_a_revision_of_an_edited_draft() {
    let Some((mut h, server, storage)) = observed_server() else {
        return;
    };
    h.fixture().write("src/main.rs", "a \nb").unwrap();
    let b = attach(&mut h, &server, &["--quiet", "--capability", SAVE_ONLY]);
    assert_eq!(served(&mut h, b).as_deref(), Some("a \nb"));
    insert(&mut h, b, 4, "c");
    storage.pause();
    h.keys("C-x C-s");
    storage.wait(&mut h);
    insert(&mut h, b, 5, "d");
    storage.release.notify_one();
    run_until(&mut h, "didSave", |h| stat(h, b, "saved") == 1);
    // Cleanup moved one space to a final newline. The lengths still match,
    // but the server's offset for 'b' points at the draft's first newline.
    assert_eq!(served(&mut h, b).as_deref(), Some("a\nbc\n"));
    let uri = uri_of(&h, "src/main.rs");
    let edit = apply_edit(&serde_json::json!([document_edit(
        &uri,
        None,
        &[text_edit(1, 0, 1, "B")]
    )]));
    let ask = |h: &mut Harness| request(h, b, "ned-test/ask", edit.clone())["result"]["applied"].clone();
    assert_eq!(ask(&mut h), false);
    assert_eq!(h.buffer("main.rs"), "a \nbcd");

    h.keys("C-x C-s");
    run_until(&mut h, "the matching save", |h| stat(h, b, "saved") == 2);
    assert_eq!(ask(&mut h), true);
    assert_eq!(h.buffer("main.rs"), "a\nBcd\n");
}

/// Delay `shutdown` so the old connection is still closing when the buffer follows the move.
#[test]
fn a_restart_during_a_server_s_edit_stops_it_after_the_operation_under_way() {
    let Some((mut h, server, storage)) = observed_server() else {
        return;
    };
    let b = attach(&mut h, &server, &["--quiet", "--stall", "shutdown=5000"]);
    let [main, moved, new] = ["src/main.rs", "src/moved.rs", "src/new.rs"].map(|path| uri_of(&h, path));
    let changes = serde_json::json!([
        {"kind": "rename", "oldUri": main, "newUri": moved},
        {"kind": "create", "uri": new},
    ]);
    let (_, _answer) = server_edit(&mut h, b, &changes);
    storage.hold_operation.store(true, Ordering::SeqCst);
    h.keys("M-y");
    storage.wait(&mut h);
    let done = Rc::new(std::cell::Cell::new(false));
    let finished = Rc::clone(&done);
    h.run("restart", move |core| async move {
        let server = core.read(|r| server_for(r.editor(), b)).unwrap().unwrap();
        server.restart();
        while server.phase() == ServerPhase::Running {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        finished.set(true);
    });
    h.wait_for(|_| done.get(), LIMIT).expect("the shutdown under way");
    storage.release.notify_one();
    let to = h.path("src/moved.rs");
    run_until(&mut h, "the buffer to follow", |h| {
        h.update(|cx| cx.editor().buffers.visiting(&to)) == Some(b)
    });
    h.settle();
    assert_eq!(h.fixture().read("src/moved.rs").as_deref(), Some(OBSERVED));
    assert!(!exists(&h, "src/new.rs"));
}

fn restart_and_wait(h: &mut Harness, b: BufferId) {
    let uri = document_uri(h, b).expect("the open document");
    let done = Rc::new(std::cell::Cell::new(false));
    let finished = Rc::clone(&done);
    h.run("restart", move |core| async move {
        let server = core
            .read(|r| server_for(r.editor(), b))
            .expect("the editor is readable")
            .expect("the buffer has a server");
        let generation = server.status().generation;
        server.restart();
        while server.status().generation <= generation
            || server.phase() != ServerPhase::Running
            || !server.is_open(&uri)
        {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        finished.set(true);
    });
    h.wait_for(|_| done.get(), LIMIT).expect("the restart");
}

/// Code actions still need the diagnostic, but its opaque `data` belongs to the old connection.
#[test]
fn a_restarted_server_gets_no_diagnostic_data_of_the_old_connection() {
    let Some((mut h, server)) = harness() else {
        return;
    };
    let b = attach(
        &mut h,
        &server,
        &[
            "--quiet",
            "--log-requests",
            "--capability",
            "codeActionProvider=true",
            "--answer",
            "textDocument/codeAction=[]",
        ],
    );
    let uri = document_uri(&mut h, b).expect("the open document");
    let range = serde_json::json!({"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}});
    let params = serde_json::json!({
        "uri": uri, "version": 1,
        "diagnostics": [{ "message": "old", "range": range, "data": {"old": 1} }]
    });
    request(&mut h, b, "ned-test/publish", params);
    h.wait_for(
        |h| {
            h.core()
                .read(|r| r.editor().diagnostics.snapshot().of(b).len() == 1)
                .unwrap_or(false)
        },
        LIMIT,
    )
    .expect("the diagnostic");
    restart_and_wait(&mut h, b);
    run(&mut h, "lsp.code_actions");
    h.wait_for(|h| h.core().activity().gate_idle, LIMIT)
        .expect("the request answered");
    let all = request(&mut h, b, "ned-test/requests", serde_json::Value::Null);
    let asked = all
        .as_array()
        .into_iter()
        .flatten()
        .find(|r| r["method"] == "textDocument/codeAction")
        .expect("a code action request");
    let sent = &asked["params"]["context"]["diagnostics"];
    assert_eq!(sent[0]["message"], "old", "{asked}");
    assert!(sent[0]["data"].is_null(), "{asked}");
}

#[test]
fn a_code_action_of_a_restarted_server_is_refused() {
    let Some((mut h, server)) = harness() else { return };
    init_lua(&mut h, r#"ned.keymap.set("global", "<f5>", "lsp.code_actions")"#);
    let uri = ned_lsp::Uri::from_file_path(&h.path("src/main.rs")).unwrap();
    let resolved = format!(
        r#"codeAction/resolve={{"title":"Rename","edit":{{"changes":{{"{uri}":[{{"range":{{"start":{{"line":1,"character":8}},"end":{{"line":1,"character":9}}}},"newText":"renamed"}}]}}}}}}"#
    );
    let main = attach(
        &mut h,
        &server,
        &[
            "--quiet",
            "--log-requests",
            "--capability",
            "codeActionProvider=true",
            "--answer",
            r#"textDocument/codeAction=[{"title":"Rename","isPreferred":true,"data":1},{"title":"Other","data":2}]"#,
            "--answer",
            &resolved,
        ],
    );
    h.wait_for(|h| phase(h, main) == Some(ServerPhase::Running), LIMIT)
        .expect("attached");
    h.keys("<f5>");
    h.wait_for(|h| h.screen().contains("default Rename"), LIMIT)
        .unwrap_or_else(|_| panic!("{}", h.screen()));
    restart_and_wait(&mut h, main);
    h.keys("RET");
    h.wait_for(|h| h.core().activity().gate_idle, LIMIT)
        .expect("action finished");
    h.settle();
    assert_eq!(h.buffer("main.rs"), TEXT);
    let stats = request(&mut h, main, "ned-test/stats", serde_json::Value::Null);
    assert!(stats["requested"]["codeAction/resolve"].is_null(), "{stats}");
}

fn phase(h: &Harness, b: BufferId) -> Option<ServerPhase> {
    h.core()
        .read(|r| server_for(r.editor(), b).map(|server| server.status().phase))
        .ok()
        .flatten()
}

/// The server requests in `done` run the core.
fn run_until(h: &mut Harness, what: &str, mut done: impl FnMut(&mut Harness) -> bool) {
    let deadline = std::time::Instant::now() + LIMIT;
    while !done(h) {
        assert!(std::time::Instant::now() < deadline, "{what}: {}", h.screen());
    }
}

fn stat(h: &mut Harness, b: BufferId, key: &str) -> u64 {
    request(h, b, "ned-test/stats", serde_json::Value::Null)[key]
        .as_u64()
        .unwrap_or_default()
}

fn complete(h: &mut Harness, name: &str) {
    run(h, "complete.at_point");
    let listed = |h: &Harness| {
        h.core()
            .read(|r| r.editor().buffers.by_name(POPUP).is_some())
            .unwrap_or(false)
            && h.buffer(POPUP).contains(name)
    };
    h.wait_for(listed, LIMIT)
        .unwrap_or_else(|_| panic!("the popup lists {name}: {}", h.screen()));
}

fn server_id(h: &Harness, b: BufferId) -> Option<u64> {
    h.core()
        .read(|r| server_for(r.editor(), b).map(|server| server.id()))
        .ok()
        .flatten()
}

/// `insertTextFormat` 2 means snippet. The range covers two typed characters after four spaces.
fn snippet_item(name: &str, kind: u32, new_text: &str, line: u32) -> serde_json::Value {
    serde_json::json!({
        "label": name, "filterText": name, "kind": kind, "insertTextFormat": 2,
        "textEdit": { "newText": new_text, "range": {
            "start": { "line": line, "character": 4 }, "end": { "line": line, "character": 6 } } },
    })
}

fn completion_buffer(h: &mut Harness, server: &str, args: &[&str], lines: &[&str]) -> BufferId {
    let b = attach(h, server, args);
    // Completion picks its providers at invocation. An attached server can still be negotiating capabilities.
    h.wait_for(|h| phase(h, b) == Some(ServerPhase::Running), LIMIT)
        .expect("the server runs");
    let text = format!("{}{}\n", "\n".repeat(10), lines.join("\n"));
    h.update(|cx| {
        let ed = cx.editor();
        let len = ed.buffers.get(b).map_or(0, |buffer| buffer.text().len());
        cx.edit(b)
            .expect("writable")
            .replace(0..len, &text)
            .expect("a replace");
    });
    b
}

fn serving_items(items: &serde_json::Value, lines: &[&str]) -> Option<(Harness, BufferId)> {
    let (mut h, server) = harness()?;
    let answer = format!("textDocument/completion={items}");
    let b = completion_buffer(&mut h, &server, &["--answer", &answer], lines);
    Some((h, b))
}

fn complete_at_end_of(h: &mut Harness, b: BufferId, line: usize, name: &str) {
    let text = h.buffer("main.rs");
    let end = text
        .split_inclusive('\n')
        .take(line + 1)
        .map(str::len)
        .sum::<usize>()
        - 1;
    complete_at(h, b, end, name);
}

fn complete_at(h: &mut Harness, b: BufferId, at: usize, name: &str) {
    h.update(|cx| {
        let ed = cx.editor();
        let view = ed.view_showing(b).expect("a window");
        if let Some(v) = ed.views.get_mut(view) {
            let primary = v.sels.primary_index();
            v.sels.set(primary, ned_text::Selection::at(at));
        }
    });
    complete(h, name);
}

#[test]
fn a_completion_after_a_crlf_save_uses_the_drafts_byte_offsets() {
    let Some((mut h, server)) = harness() else { return };
    h.fixture().write("src/main.rs", "xy\r\n").unwrap();
    let edits = serde_json::json!([text_edit(1, 0, 1, "X")]);
    let answer = format!("textDocument/completion=[{}]", item_with("HashMap", &edits));
    let b = attach(
        &mut h,
        &server,
        &["--quiet", "--capability", SAVE_ONLY, "--answer", &answer],
    );
    assert_eq!(served(&mut h, b).as_deref(), Some("xy\r\n"));
    insert(&mut h, b, 0, "Ha\n");
    h.keys("C-x C-s");
    run_until(&mut h, "didSave", |h| stat(h, b, "saved") == 1);
    // The server's byte offset for x points at y in the draft.
    assert_eq!(served(&mut h, b).as_deref(), Some("Ha\r\nxy\r\n"));
    assert_eq!(h.buffer("main.rs"), "Ha\nxy\r\n");
    complete_at(&mut h, b, 2, "HashMap");
    h.keys("TAB");
    h.settle();
    assert_eq!(h.buffer("main.rs"), "HashMap\nXy\r\n");
}

/// Only typing at point extends the completion prefix. Edits by another client must survive.
#[test]
fn accepting_a_completion_replaces_no_text_added_meanwhile() {
    let items = serde_json::json!([{
        "label": "foobaz", "filterText": "foobaz", "kind": 3,
        "textEdit": { "newText": "foobaz", "range": {
            "start": { "line": 10, "character": 4 }, "end": { "line": 10, "character": 10 } } },
    }]);
    // The word starts at byte 14: ten line breaks and four blanks. Point is after `foo`.
    let cases: [(&str, &str, std::ops::Range<usize>, &str, &str); 6] = [
        ("nothing", "", 0..0, "", "    foobaz"),
        ("after the word", "", 20..20, "; // keep", "    foobaz; // keep"),
        ("typed at point", "b", 0..0, "", "    foobaz"),
        ("typed, and after the word", "b", 21..21, ";", "    foobaz;"),
        ("the rest of the word deleted", "", 17..20, "", "    foobaz"),
        (
            "into the rest of the word",
            "",
            18..18,
            ";keep;",
            "    foob;keep;ar",
        ),
    ];
    for (what, typed, at, written, result) in cases {
        let Some((mut h, b)) = serving_items(&items, &["    foobar"]) else {
            return;
        };
        complete_at(&mut h, b, 17, "foobaz");
        h.type_text(typed);
        if !(at.is_empty() && written.is_empty()) {
            h.update(|cx| cx.edit(b).unwrap().replace(at, written).unwrap());
        }
        h.keys("TAB");
        h.settle();
        assert_eq!(h.buffer("main.rs").lines().nth(10), Some(result), "{what}");
    }
}

const IMPORT: &str = "use std::collections::HashMap;\n";

/// Allow time for the intervening edits even on a busy machine.
const LATE: &str = "completionItem/resolve=1500";

fn imported(after: &str) -> String {
    format!("{IMPORT}{}    HashMap{after}\n", "\n".repeat(10))
}

fn import_at(line: u32) -> String {
    let at = serde_json::json!({ "line": line, "character": 0 });
    let item = serde_json::json!({
        "label": "HashMap",
        "additionalTextEdits": [{ "newText": IMPORT, "range": { "start": at, "end": at } }],
    });
    format!("completionItem/resolve={item}")
}

fn importing(args: &[&str]) -> Option<(Harness, BufferId)> {
    let (mut h, server) = harness()?;
    let items = serde_json::json!([{ "label": "HashMap", "kind": 22, "data": { "import": 1 } }]);
    let answer = format!("textDocument/completion={items}");
    let args = [&["--quiet", "--log-requests", "--answer", &answer], args].concat();
    let b = completion_buffer(&mut h, &server, &args, &["    Ha"]);
    complete_at_end_of(&mut h, b, 10, "HashMap");
    Some((h, b))
}

/// Wait for the server in real time without advancing the editor's clock.
fn wait_for_text(h: &mut Harness, text: &str) {
    if h.wait_for(|h| h.buffer("main.rs") == text, LIMIT).is_err() {
        panic!("{:?} instead of {text:?}; {:?}", h.buffer("main.rs"), h.echo());
    }
}

fn popup_open(h: &Harness) -> bool {
    h.core()
        .read(|r| r.editor().buffers.by_name(POPUP).is_some())
        .unwrap_or(false)
}

fn unimported(line: &str) -> String {
    format!("{}{line}\n", "\n".repeat(10))
}

#[test]
fn a_read_only_buffer_refuses_an_accepted_completion() {
    let asked = serde_json::json!({ "label": "HashMap", "kind": 22, "data": 1 });
    let ranged = snippet_item("HashMap", 22, "HashMap", 10);
    let mut ready = asked.clone();
    let here = serde_json::json!({ "line": 0, "character": 0 });
    ready["additionalTextEdits"] =
        serde_json::json!([{ "newText": IMPORT, "range": { "start": here, "end": here } }]);
    for item in [asked, ranged, ready] {
        let Some((mut h, server)) = harness() else {
            return;
        };
        let answer = format!("textDocument/completion=[{item}]");
        let import = import_at(0);
        let args = [
            "--quiet",
            "--log-requests",
            "--answer",
            &answer,
            "--answer",
            &import,
        ];
        let b = completion_buffer(&mut h, &server, &args, &["    Ha"]);
        h.update(|cx| {
            if let Some(buffer) = cx.editor().buffers.get_mut(b) {
                buffer.flags.insert(ned_core::buffer::BufferFlags::READ_ONLY);
            }
        });
        complete_at_end_of(&mut h, b, 10, "HashMap");
        h.keys("TAB");
        h.settle();
        let stats = request(&mut h, b, "ned-test/stats", serde_json::Value::Null);
        let resolved = &stats["requested"]["completionItem/resolve"];
        assert!(resolved.is_null(), "{item}: {stats}");
        assert_eq!(h.buffer("main.rs"), unimported("    Ha"), "{item}");
    }
}

#[test]
fn a_queued_save_cannot_overtake_an_accepted_completion() {
    let Some((mut h, _)) = importing(&["--answer", &import_at(0), "--stall", LATE]) else {
        return;
    };
    h.keys("TAB");
    h.advance(Duration::from_millis(25));
    h.keys("C-x C-s");
    // The gate can wake first when both deadlines have passed.
    let jump = Duration::from_millis(260);
    h.update(|cx| assert!(cx.gate().expired(cx.services().clock.now() + jump).is_empty()));
    h.advance(jump);
    h.settle();
    let saved = h.fixture().read("src/main.rs").expect("saved file");
    assert!(saved.contains("    HashMap\n"), "{saved:?}");
}

#[test]
fn a_late_import_respects_a_killed_or_read_only_buffer() {
    for killed in [true, false] {
        let Some((mut h, b)) = importing(&["--answer", &import_at(0), "--stall", LATE]) else {
            return;
        };
        h.keys("TAB");
        h.advance(Duration::from_millis(150));
        assert_eq!(h.buffer("main.rs"), unimported("    HashMap"));
        h.update(|cx| {
            let ed = cx.editor();
            if killed {
                ed.kill_buffer(b);
            } else if let Some(buffer) = ed.buffers.get_mut(b) {
                buffer.flags.insert(ned_core::buffer::BufferFlags::READ_ONLY);
            }
        });
        no_import_waits(&mut h);
        if !killed {
            assert_eq!(h.buffer("main.rs"), unimported("    HashMap"));
        }
    }
}

#[test]
fn disabling_snippets_applies_to_the_open_completion_popup() {
    let Some((mut h, server)) = harness() else {
        return;
    };
    init_lua(&mut h, "ned.opt.lsp.snippets = true");
    let item = snippet_item("calc", 3, "calc(${1:count})$0", 10);
    let answer = format!("textDocument/completion=[{item}]");
    let b = completion_buffer(&mut h, &server, &["--answer", &answer], &["    ca"]);
    complete_at_end_of(&mut h, b, 10, "calc");
    lua(&mut h, "ned.opt.lsp.snippets = false");
    h.keys("TAB");
    wait_for_text(&mut h, &unimported("    calc"));
}

#[test]
fn disabling_snippets_removes_postfix_templates_and_their_edits() {
    let Some((mut h, server)) = harness() else {
        return;
    };
    init_lua(&mut h, "ned.opt.lsp.snippets = true");
    let items = serde_json::json!([{
        "label": "for", "sortText": "0", "kind": 15, "insertTextFormat": 2,
        "textEdit": text_edit(10, 4, 12, "for ${1:item} in items { $0 }"),
        "additionalTextEdits": inserting(IMPORT, 0)
    }, {
        "label": "fold", "kind": 2, "insertTextFormat": 2, "insertText": "fold(${1:init})$0"
    }]);
    let answer = format!("textDocument/completion={items}");
    let b = completion_buffer(&mut h, &server, &["--answer", &answer], &["    items.fo"]);
    complete_at_end_of(&mut h, b, 10, "for");
    lua(&mut h, "ned.opt.lsp.snippets = false");
    h.settle();
    let rows = h.buffer(POPUP);
    assert!(rows.contains("fold") && !rows.contains("for"), "{rows}");
    h.keys("TAB");
    wait_for_text(&mut h, &unimported("    items.fold"));
}

#[test]
fn disabling_server_snippets_keeps_user_snippets_in_the_merged_popup() {
    let Some((mut h, server)) = harness() else { return };
    init_lua(
        &mut h,
        r#"ned.opt.lsp.snippets = true
           ned.snippet.define{ key = "call_local", body = "local(${1:arg})$0" }"#,
    );
    let template = snippet_item("call_server", 15, "server(${1:arg})$0", 10);
    let function = snippet_item("calculate", 3, "calculate(${1:count})$0", 10);
    let answer = format!("textDocument/completion=[{template},{function}]");
    completion_buffer(&mut h, &server, &["--answer", &answer], &["    ca", "ca"]);
    lua(&mut h, "ned.view.current():set_selections({16,19})");
    complete(&mut h, "call_server");
    lua(&mut h, "ned.opt.lsp.snippets = false");
    h.settle();
    let rows = h.buffer(POPUP);
    assert!(
        rows.contains("call_local") && rows.contains("calculate"),
        "{rows}"
    );
    assert!(!rows.contains("call_server"), "{rows}");
    h.keys("TAB");
    wait_for_text(&mut h, &unimported("    local(arg)\nlocal(arg)"));
}

#[test]
fn a_completion_import_is_shared_by_matching_cursors_in_one_undo_step() {
    let ready = item_with("HashMap", &inserting(IMPORT, 0));
    let resolve = serde_json::json!({ "label": "HashMap", "kind": 22, "data": 1 });
    for item in [ready, resolve] {
        let Some((mut h, server)) = harness() else { return };
        let answer = format!("textDocument/completion=[{item}]");
        let import = import_at(0);
        let args = ["--quiet", "--answer", &answer, "--answer", &import];
        completion_buffer(&mut h, &server, &args, &["\tH", "    Ha", "other"]);
        lua(
            &mut h,
            "ned.view.current():set_selections({12,19,25}, {primary=2})",
        );
        complete(&mut h, "HashMap");
        h.keys("TAB");
        let expected = unimported("\tHashMap\n    HashMap\nother");
        wait_for_text(&mut h, &format!("{IMPORT}{expected}"));
        h.type_text("!");
        assert_eq!(
            h.buffer("main.rs"),
            format!("{IMPORT}{}", unimported("\tHashMap!\n    HashMap!\nother!"))
        );
        h.keys("C-/ C-/");
        wait_for_text(&mut h, &unimported("\tH\n    Ha\nother"));
    }
}

fn resolving_late(item: &serde_json::Value, resolved: &str, lines: &[&str]) -> Option<(Harness, BufferId)> {
    let (mut h, server) = harness()?;
    let answer = format!("textDocument/completion=[{item}]");
    let args = [
        "--quiet", "--answer", &answer, "--answer", resolved, "--stall", LATE,
    ];
    let b = completion_buffer(&mut h, &server, &args, lines);
    Some((h, b))
}

#[test]
fn a_late_import_is_still_needed_after_deleting_only_the_primary_completion() {
    let item = serde_json::json!({"label":"HashMap","data":1});
    let Some((mut h, b)) = resolving_late(&item, &import_at(0), &["Ha", "Ha"]) else {
        return;
    };
    lua(&mut h, "ned.view.current():set_selections({12,15})");
    complete(&mut h, "HashMap");
    h.keys("TAB");
    h.advance(Duration::from_millis(150));
    assert_eq!(h.buffer("main.rs"), unimported("HashMap\nHashMap"));
    h.update(|cx| cx.edit(b).and_then(|mut tx| tx.replace(10..17, "")))
        .expect("delete only the first name");
    wait_for_text(&mut h, &format!("{IMPORT}{}", unimported("\nHashMap")));
}

#[test]
fn a_late_edit_beside_a_deleted_primary_must_still_be_a_whole_line_import() {
    let item = serde_json::json!({"label":"HashMap","data":1});
    let suffix = item_with("HashMap", &serde_json::json!([text_edit(10, 2, 2, "::new()")]));
    for (answer, kept) in [
        (format!("completionItem/resolve={suffix}"), ""),
        (import_at(10), IMPORT),
    ] {
        let Some((mut h, b)) = resolving_late(&item, &answer, &["Ha", "Ha"]) else {
            return;
        };
        lua(&mut h, "ned.view.current():set_selections({12,15})");
        complete(&mut h, "HashMap");
        h.keys("TAB");
        h.advance(Duration::from_millis(150));
        assert_eq!(h.buffer("main.rs"), unimported("HashMap\nHashMap"));
        h.update(|cx| cx.edit(b).and_then(|mut tx| tx.replace(10..17, "")))
            .expect("delete only the first name");
        no_import_waits(&mut h);
        assert_eq!(h.buffer("main.rs"), unimported(&format!("{kept}\nHashMap")));
    }
}

#[test]
fn a_late_import_follows_the_primary_past_an_earlier_multiline_completion() {
    let item = serde_json::json!({"label":"HashMap","insertText":"HashMap(\n)","data":1});
    for edited in [false, true] {
        let Some((mut h, b)) = resolving_late(&item, &import_at(0), &["\tHa", "    Ha"]) else {
            return;
        };
        lua(&mut h, "ned.view.current():set_selections({13,20}, {primary=2})");
        complete(&mut h, "HashMap");
        h.keys("TAB");
        h.advance(Duration::from_millis(150));
        let mut text = unimported("\tHashMap(\n\t)\n    HashMap(\n    )");
        assert_eq!(h.buffer("main.rs"), text);
        if edited {
            // A separate change before the primary still makes the position ambiguous.
            insert_above(&mut h, b, "// header\n");
            text.insert_str(0, "// header\n");
        }
        h.advance(Duration::from_millis(500));
        assert_eq!(served(&mut h, b).as_deref(), Some(text.as_str()));
        no_import_waits(&mut h);
        if !edited {
            text.insert_str(0, IMPORT);
        }
        assert_eq!(h.buffer("main.rs"), text);
    }
}

#[test]
fn a_completion_never_edits_new_cursor_targets_while_resolving_an_import() {
    let item = serde_json::json!({"label":"HashMap","data":1});
    let Some((mut h, b)) = resolving_late(&item, &import_at(0), &["Ha", "Ha", "Ha"]) else {
        return;
    };
    lua(&mut h, "ned.view.current():set_selections({12,15})");
    complete(&mut h, "HashMap");
    h.keys("TAB");
    h.advance(Duration::from_millis(25));
    h.update(|cx| {
        let ed = cx.editor();
        let view = ed.view_showing(b).expect("a window");
        ed.views[view].sels.set(1, ned_text::Selection::at(18));
    });
    h.advance(Duration::from_millis(150));
    wait_for_text(&mut h, &format!("{IMPORT}{}", unimported("HashMap\nHa\nHa")));
}

#[test]
fn resolving_a_completion_keeps_new_regions_ending_at_the_original_heads() {
    for (format, body, inserted) in [
        (1, "HashMap", "HashMap"),
        (2, "HashMap(${1:key})$0", "HashMap(key)"),
    ] {
        let item = serde_json::json!({
            "label": "HashMap", "insertTextFormat": format, "insertText": body, "data": 1,
        });
        let Some((mut h, b)) = resolving_late(&item, &import_at(0), &["\tHa", "    Ha"]) else {
            return;
        };
        lua(
            &mut h,
            "ned.opt.lsp.snippets = true; ned.view.current():set_selections({13,20}, {primary=2})",
        );
        complete(&mut h, "HashMap");
        h.keys("TAB");
        h.advance(Duration::from_millis(25));
        h.update(|cx| {
            let ed = cx.editor();
            let view = ed.view_showing(b).expect("a window");
            let sels = &mut ed.views[view].sels;
            sels.update(|i, s| s.mark = Some([10, 14][i]));
            sels.set_region(ned_text::RegionState::Active);
        });
        h.advance(Duration::from_millis(150));
        let expected = unimported(&format!("\tHa\n    {inserted}"));
        assert_eq!(h.buffer("main.rs"), expected);
        h.update(|cx| {
            let ed = cx.editor();
            let view = ed.view_showing(b).expect("a window");
            let sels = &ed.views[view].sels;
            assert!(sels.region.is_active());
            assert_eq!(sels.primary_index(), 1);
            assert_eq!(sels.region(0), Some(10..13));
            assert_eq!(sels.region(1), Some(14..expected.len() - 1));
        });
    }
}

#[test]
fn moving_a_cursor_during_resolve_cleans_only_its_original_filter_in_an_unchanged_buffer() {
    for edited in [false, true] {
        let item = serde_json::json!({"label":"HashMap","data":1});
        let Some((mut h, b)) = resolving_late(&item, &import_at(0), &["Ha", "Ha", "Ha Map"]) else {
            return;
        };
        lua(&mut h, "ned.view.current():set_selections({12,15}, {primary=2})");
        complete(&mut h, "HashMap");
        h.keys("M-SPC").type_text("Map");
        h.keys("TAB");
        h.advance(Duration::from_millis(25));
        assert_eq!(h.buffer("main.rs"), unimported("Ha Map\nHa Map\nHa Map"));
        // Cross the primary onto identical text that the popup never inserted.
        h.update(|cx| {
            let ed = cx.editor();
            let view = ed.view_showing(b).expect("a window");
            ed.views[view].sels.set(0, ned_text::Selection::at(30));
        });
        if edited {
            h.update(|cx| cx.edit(b).unwrap().insert(16, "!").unwrap());
        }
        h.advance(Duration::from_millis(150));
        let first = if edited { "Ha Map!" } else { "Ha" };
        let expected = format!("{IMPORT}{}", unimported(&format!("{first}\nHashMap\nHa Map")));
        wait_for_text(&mut h, &expected);
        h.update(|cx| {
            let ed = cx.editor();
            let view = ed.view_showing(b).expect("a window");
            let sels = &ed.views[view].sels;
            let heads: Vec<_> = sels.as_slice().iter().map(|s| s.head).collect();
            assert_eq!(heads, [expected.len() - "\nHa Map\n".len(), expected.len() - 1]);
            assert_eq!(sels.primary_index(), 0);
        });
    }
}

#[test]
fn a_server_snippet_indents_and_mirrors_each_cursor_separately() {
    let Some((mut h, server)) = harness() else { return };
    init_lua(&mut h, "ned.opt.lsp.snippets = true");
    let item = snippet_item(
        "calc",
        3,
        "calc(\n  ${1:x}, $1, $TM_LINE_NUMBER, $TM_CURRENT_WORD, [$TM_CURRENT_LINE]\n)$0",
        11,
    );
    let answer = format!("textDocument/completion=[{item}]");
    completion_buffer(&mut h, &server, &["--answer", &answer], &["\tc", "    ca"]);
    lua(&mut h, "ned.view.current():set_selections({12,19}, {primary=2})");
    complete(&mut h, "calc");
    // The filter should not replace either cursor's word in the snippet.
    h.keys("M-SPC").type_text("lc");
    h.keys("TAB");
    wait_for_text(
        &mut h,
        &unimported("\tcalc(\n\t  x, x, 11, c, [\tc]\n\t)\n    calc(\n      x, x, 12, ca, [    ca]\n    )"),
    );
    h.type_text("key");
    h.keys("TAB");
    h.type_text(";");
    wait_for_text(
        &mut h,
        &unimported(
            "\tcalc(\n\t  key, key, 11, c, [\tc]\n\t);\n    calc(\n      key, key, 12, ca, [    ca]\n    );",
        ),
    );
}

#[test]
fn a_plain_multiline_completion_indents_each_cursor_unless_the_server_requests_verbatim_text() {
    for (mode, expected) in [
        (2, "\tcalc(\n\t  $1\n\t)\n    calc(\n      $1\n    )"),
        (1, "\tcalc(\n  $1\n)\n    calc(\n  $1\n)"),
    ] {
        let items = serde_json::json!([{
            "label": "calc", "insertText": "calc(\n  $1\n)", "insertTextMode": mode,
        }]);
        let Some((mut h, _)) = serving_items(&items, &["\tca", "    ca"]) else {
            return;
        };
        lua(&mut h, "ned.view.current():set_selections({13,20}, {primary=2})");
        complete(&mut h, "calc");
        h.keys("TAB");
        wait_for_text(&mut h, &unimported(expected));
    }
}

#[test]
fn multiline_completions_follow_the_server_s_indentation_edits_at_each_cursor() {
    let Some((mut h, server)) = harness() else { return };
    init_lua(&mut h, "ned.opt.lsp.snippets = true");
    let item = serde_json::json!({
        "label": "candidate", "insertTextFormat": 2,
        // Both edits arrive with Windows line endings in an LF buffer.
        "textEdit": text_edit(11, 4, 7, "candidate(\r\n  ${1:名}, $1\r\n)$0"),
        "additionalTextEdits": [
            text_edit(0, 0, 0, "use 色;\r\n"), text_edit(10, 0, 1, "    "), text_edit(11, 0, 4, "\t"),
        ],
    });
    let answer = format!("textDocument/completion=[{item}]");
    completion_buffer(&mut h, &server, &["--answer", &answer], &["\tcan", "    can"]);
    lua(&mut h, "ned.view.current():set_selections({14,22}, {primary=2})");
    complete(&mut h, "candidate");
    h.keys("TAB");
    let both = |value: &str, suffix: &str| {
        let line =
            |indent: &str| format!("{indent}candidate(\n{indent}  {value}, {value}\n{indent}){suffix}");
        let lines = unimported(&format!("{}\n{}", line("    "), line("\t")));
        format!("use 色;\n{lines}")
    };
    wait_for_text(&mut h, &both("名", ""));
    h.type_text("key");
    h.keys("TAB");
    h.type_text("!");
    assert_eq!(h.buffer("main.rs"), both("key", "!"));
}

#[test]
fn a_prefix_completion_reuses_matching_word_endings_at_each_cursor() {
    for (item, import) in [
        (serde_json::json!({"label": "candidate"}), ""),
        (
            serde_json::json!({"label": "candidate", "textEdit": text_edit(10, 0, 3, "candidate")}),
            "",
        ),
        (
            serde_json::json!({
                "label": "candidate", "additionalTextEdits": [text_edit(0, 0, 0, "use x;\n")],
            }),
            "use x;\n",
        ),
    ] {
        let items = serde_json::json!([item, {"label":"candidate_1"}]);
        let Some((mut h, _)) = serving_items(&items, &["candate", "can", "canOther", "candidate"]) else {
            return;
        };
        lua(&mut h, "ned.view.current():set_selections({13,21,25,34})");
        complete(&mut h, "candidate");
        h.keys("TAB");
        let expected = |s: &str| format!("{import}{}", unimported(s));
        wait_for_text(
            &mut h,
            &expected("candidate\ncandidate\ncandidateOther\ncandidate"),
        );
        h.type_text("!");
        assert_eq!(
            h.buffer("main.rs"),
            expected("candidate!\ncandidate!\ncandidate!Other\ncandidate!")
        );
    }
}

#[test]
fn overlapping_cursors_share_the_completion_inside_surrounding_server_edits() {
    for (format, body, accepted, typed) in [
        (1, "candidate", "candidate", "candidate!"),
        (2, "candidate(${1:x})$0", "candidate(x)", "candidate(!)"),
    ] {
        let Some((mut h, server)) = harness() else { return };
        init_lua(&mut h, "ned.opt.lsp.snippets = true");
        let item = serde_json::json!({
            "label": "candidate", "insertTextFormat": format,
            "textEdit": text_edit(10, 0, 2, body),
            "additionalTextEdits": [
                text_edit(10, 0, 0, "use X;\n["), text_edit(10, 2, 2, "]"),
            ],
        });
        let answer = format!("textDocument/completion=[{item}]");
        completion_buffer(&mut h, &server, &["--answer", &answer], &["ca", "candate", "zz"]);
        // c|a| and can|da|te each have two cursors in the same replacement.
        lua(
            &mut h,
            "ned.view.current():set_selections({11,12,16,18,23}, {primary=2})",
        );
        complete(&mut h, "candidate");
        h.keys("TAB");
        wait_for_text(
            &mut h,
            &unimported(&format!("use X;\n[{accepted}]\n{accepted}\nzz")),
        );
        h.type_text("!");
        assert_eq!(
            h.buffer("main.rs"),
            unimported(&format!("use X;\n[{typed}]\n{typed}\nzz!"))
        );
    }
}

#[test]
fn other_cursors_match_the_completion_filter_before_expanding_the_replacement() {
    let resolved = item_with("lookup", &inserting("use fetch;\n", 0));
    let resolve = format!("completionItem/resolve={resolved}");
    for (item, expected) in [
        (
            serde_json::json!({"label": "candidate", "insertText": "fetch()"}),
            unimported("fetch()\nfe\nfetch()\nloo"),
        ),
        (
            serde_json::json!({
                "label": "lookup", "filterText": "candidate", "insertTextFormat": 2,
                "textEdit": text_edit(10, 0, 2, "fetch($TM_CURRENT_WORD, ${1:x})$0"),
            }),
            unimported("fetch(ca, x)\nfe\nfetch(can, x)\nloo"),
        ),
        (
            serde_json::json!({
                "label": "lookup", "filterText": "candidate", "insertText": "fetch()", "data": 1,
            }),
            format!("use fetch;\n{}", unimported("fetch()\nfe\nfetch()\nloo")),
        ),
    ] {
        let Some((mut h, server)) = harness() else { return };
        init_lua(&mut h, "ned.opt.lsp.snippets = true");
        let answer = format!("textDocument/completion=[{item}]");
        let args = ["--answer", &answer, "--answer", &resolve];
        completion_buffer(&mut h, &server, &args, &["ca", "fe", "can", "loo"]);
        lua(&mut h, "ned.view.current():set_selections({12,15,19,23})");
        complete(&mut h, item["label"].as_str().unwrap());
        h.keys("TAB");
        wait_for_text(&mut h, &expected);
    }
}

#[test]
fn a_shorter_prefix_cannot_claim_a_word_before_a_matching_server_range() {
    for (line, selections, filter) in [
        (10, "{13,19,21,27}, {primary=1}", false),
        (11, "{11,13,21,27}, {primary=3}", false),
        (10, "{13,19,21,27}, {primary=1}", true),
        (11, "{11,13,21,27}, {primary=3}", true),
    ] {
        let items = serde_json::json!([{
            "label": "candidate", "textEdit": text_edit(line, 0, 7, "candidate"),
            "additionalTextEdits": [text_edit(0, 0, 0, "use 色;\n")],
        }]);
        let Some((mut h, _)) = serving_items(&items, &["candate", "candate", "candate"]) else {
            return;
        };
        // The primary is at can|date. The other word has c|an|date, and
        // the last line has only c|andate so its text must stay untouched.
        lua(
            &mut h,
            &format!("ned.view.current():set_selections({selections})"),
        );
        complete(&mut h, "candidate");
        if filter {
            h.keys("M-SPC").type_text("date");
        }
        h.keys("TAB");
        let expected = |s: &str| format!("use 色;\n{}", unimported(s));
        wait_for_text(&mut h, &expected("candidate\ncandidate\ncandate"));
        h.type_text("!");
        assert_eq!(h.buffer("main.rs"), expected("candidate!\ncandidate!\nc!andate"));
    }
}

#[test]
fn a_server_replacement_requires_the_same_suffix_and_skips_shared_edits() {
    let items = serde_json::json!([{
        "label": "foobaz", "textEdit": text_edit(10, 0, 6, "foobaz"),
        "additionalTextEdits": [text_edit(14, 0, 6, "from_server")],
    }]);
    let lines = ["foobar", "foobar", "foobee", "foobars", "foobar"];
    let Some((mut h, _)) = serving_items(&items, &lines) else {
        return;
    };
    // Point is after `foo` on each line.
    lua(&mut h, "ned.view.current():set_selections({13,20,27,34,42})");
    complete(&mut h, "foobaz");
    h.keys("TAB");
    wait_for_text(
        &mut h,
        &unimported("foobaz\nfoobaz\nfoobee\nfoobars\nfrom_server"),
    );
}

#[test]
fn extra_server_edits_can_touch_or_cover_temporary_filters_at_other_cursors() {
    let items = serde_json::json!([{
        "label": "candidate", "textEdit": text_edit(13, 0, 3, "candidate"),
        "additionalTextEdits": [
            text_edit(10, 0, 3, "first"), text_edit(11, 0, 5, "second"),
            text_edit(12, 3, 3, ";"), text_edit(13, 3, 3, ";"),
        ],
    }]);
    let Some((mut h, _)) = serving_items(&items, &["can", "candy", "can", "can"]) else {
        return;
    };
    lua(
        &mut h,
        "ned.view.current():set_selections({13,17,23,27}, {primary=4})",
    );
    complete(&mut h, "candidate");
    h.keys("M-SPC").type_text("date");
    h.keys("TAB");
    wait_for_text(&mut h, &unimported("first\nsecond\ncandidate;\ncandidate;"));
}

#[test]
fn a_postfix_completion_only_repeats_at_the_same_expression() {
    let lines = [
        "    items.fo",
        "\titems.fo",
        "other.items.fo",
        "other.fo",
        "other.\titems.fo",
        "other:: items.fo",
        "other.",
        "    items.fo",
        "other::",
        "\titems.fo",
    ];
    for (start, extra) in [(4, vec![]), (10, vec![text_edit(10, 4, 10, "")])] {
        let items = serde_json::json!([{
            "label": "for", "textEdit": text_edit(10, start, 12, "for it in items {}"),
            "additionalTextEdits": extra,
        }]);
        let Some((mut h, _)) = serving_items(&items, &lines) else {
            return;
        };
        lua(
            &mut h,
            "ned.view.current():set_selections({22,32,47,56,72,89,109,127})",
        );
        complete(&mut h, "for");
        h.keys("TAB");
        wait_for_text(
            &mut h,
            &unimported(
                "    for it in items {}\n\tfor it in items {}\nother.items.fo\nother.fo\nother.\titems.fo\nother:: items.fo\nother.\n    items.fo\nother::\n\titems.fo",
            ),
        );
    }
}

#[test]
fn a_postfix_rewrite_rechecks_its_receiver_while_resolving() {
    let item = serde_json::json!({
        "label": "for", "data": 1, "textEdit": text_edit(10, 0, 8, "for it in items {}"),
    });
    let answer = format!("completionItem/resolve={item}");
    let Some((mut h, b)) = resolving_late(&item, &answer, &["items.fo", "items.fo"]) else {
        return;
    };
    lua(&mut h, "ned.view.current():set_selections({18,27})");
    complete(&mut h, "for");
    h.keys("TAB");
    h.advance(Duration::from_millis(25));
    h.update(|cx| cx.edit(b).unwrap().insert(10, "other.").unwrap());
    h.advance(Duration::from_millis(150));
    h.wait_for(|h| h.core().activity().gate_idle, LIMIT)
        .expect("the completion finished");
    assert_eq!(h.buffer("main.rs"), unimported("other.items.fo\nitems.fo"));
}

#[test]
fn a_postfix_rewrite_cannot_run_without_its_receiver_deletion() {
    for bad in [text_edit(10, 6, 8, "conflict"), text_edit(0, 0, 1000, "invalid")] {
        let edits = serde_json::json!([text_edit(10, 0, 6, ""), bad]);
        let mut item = item_with("for", &edits);
        item["textEdit"] = text_edit(10, 6, 8, "for it in items {}");
        let resolve = format!("completionItem/resolve={item}");
        for offered in [
            item,
            serde_json::json!({
                "label": "for", "data": 1, "textEdit": text_edit(10, 6, 8, "for it in items {}"),
            }),
        ] {
            let Some((mut h, server)) = harness() else { return };
            let answer = format!("textDocument/completion=[{offered}]");
            let args = ["--answer", &answer, "--answer", &resolve];
            completion_buffer(&mut h, &server, &args, &["items.fo", "other.fo"]);
            lua(&mut h, "ned.view.current():set_selections({18,27})");
            complete(&mut h, "for");
            h.keys("TAB");
            h.wait_for(|h| h.core().activity().gate_idle, LIMIT)
                .expect("the completion finished");
            assert_eq!(h.buffer("main.rs"), unimported("items.fo\nother.fo"));
        }
    }
}

#[test]
fn a_postfix_completion_indents_from_the_start_of_the_deleted_receiver() {
    let items = serde_json::json!([{
        "label": "candidate", "insertTextMode": 2,
        "textEdit": text_edit(11, 7, 10, "candidate(\n value\n)"),
        "additionalTextEdits": [text_edit(11, 0, 7, "")],
    }]);
    let Some((mut h, _)) = serving_items(&items, &["\titems.can", "\titems.can"]) else {
        return;
    };
    lua(&mut h, "ned.view.current():set_selections({20,31}, {primary=2})");
    complete(&mut h, "candidate");
    h.keys("TAB");
    wait_for_text(
        &mut h,
        &unimported("candidate(\n value\n)\ncandidate(\n value\n)"),
    );
}

#[test]
fn a_late_postfix_deletion_does_not_leave_a_partial_rewrite_at_other_cursors() {
    for separator in [".", ". ", "::"] {
        let first = format!("items{separator}");
        let other = format!("other{separator}fo");
        let start = u32::try_from(first.len()).unwrap();
        let body = "for it in items {}";
        let item = serde_json::json!({
            "label": "for", "data": 1, "textEdit": text_edit(10, start, start + 2, body),
        });
        let resolved = item_with("for", &serde_json::json!([text_edit(10, 0, start, "")]));
        let answer = format!("completionItem/resolve={resolved}");
        let Some((mut h, _)) = resolving_late(&item, &answer, &[&format!("{first}fo"), &other]) else {
            return;
        };
        let a = 10 + first.len() + 2;
        let b = a + 1 + other.len();
        lua(&mut h, &format!("ned.view.current():set_selections({{{a},{b}}})"));
        complete(&mut h, "for");
        h.keys("TAB");
        h.advance(Duration::from_millis(150));
        assert_eq!(
            h.buffer("main.rs"),
            unimported(&format!("{first}{body}\n{other}"))
        );
        wait_for_text(&mut h, &unimported(&format!("{body}\n{other}")));
    }
}

#[test]
fn a_method_repeats_while_resolving_but_a_deleted_primary_keeps_its_receiver() {
    let item = serde_json::json!({
        "label": "fold", "kind": 2, "data": 1, "textEdit": text_edit(10, 6, 8, "fold()"),
    });
    let resolved = item_with("fold", &serde_json::json!([text_edit(10, 0, 6, "")]));
    let answer = format!("completionItem/resolve={resolved}");
    let Some((mut h, b)) = resolving_late(&item, &answer, &["items.fo", "other.fo"]) else {
        return;
    };
    lua(&mut h, "ned.view.current():set_selections({18,27})");
    complete(&mut h, "fold");
    h.keys("TAB");
    h.advance(Duration::from_millis(150));
    assert_eq!(h.buffer("main.rs"), unimported("items.fold()\nother.fold()"));
    h.update(|cx| cx.edit(b).and_then(|mut tx| tx.replace(16..22, "")))
        .expect("delete the primary completion");
    no_import_waits(&mut h);
    assert_eq!(h.buffer("main.rs"), unimported("items.\nother.fold()"));
}

#[test]
fn an_import_at_the_start_of_the_first_word_is_shared() {
    let items = serde_json::json!([{
        "label": "HashMap", "textEdit": text_edit(0, 0, 2, "HashMap"),
        "additionalTextEdits": [text_edit(0, 0, 0, IMPORT)],
    }]);
    let Some((mut h, b)) = serving_items(&items, &["Ha", "Ha"]) else {
        return;
    };
    h.update(|cx| cx.edit(b).and_then(|mut tx| tx.replace(0..10, "")))
        .expect("remove the leading empty lines");
    lua(&mut h, "ned.view.current():set_selections({2,5})");
    complete(&mut h, "HashMap");
    h.keys("TAB");
    wait_for_text(&mut h, &format!("{IMPORT}HashMap\nHashMap\n"));
    h.type_text("!");
    assert_eq!(h.buffer("main.rs"), format!("{IMPORT}HashMap!\nHashMap!\n"));
}

#[test]
fn a_shared_import_stays_outside_the_first_snippet_field_in_a_crlf_file() {
    for late in [false, true] {
        let Some((mut h, server)) = harness() else { return };
        init_lua(&mut h, "ned.opt.lsp.snippets = true");
        h.fixture().write("src/main.rs", "Ha\r\n    Ha\r\n").unwrap();
        let mut item = serde_json::json!({
            "label": "HashMap", "insertTextFormat": 2, "insertText": "${1:HashMap}($1)$0",
        });
        if late {
            item["data"] = serde_json::json!(1);
        } else {
            item["additionalTextEdits"] = serde_json::json!([text_edit(0, 0, 0, IMPORT)]);
        }
        let answer = format!("textDocument/completion=[{item}]");
        let import = import_at(0);
        let args = [
            "--quiet", "--answer", &answer, "--answer", &import, "--stall", LATE,
        ];
        let b = attach(&mut h, &server, &args);
        h.wait_for(|h| phase(h, b) == Some(ServerPhase::Running), LIMIT)
            .expect("the server runs");
        lua(&mut h, "ned.view.current():set_selections({2,10}, {primary=2})");
        complete(&mut h, "HashMap");
        h.keys("TAB");
        h.advance(Duration::from_millis(150));
        let both = |name: &str, after: &str| {
            let line = format!("{name}({name}){after}\r\n");
            format!("use std::collections::HashMap;\r\n{line}    {line}")
        };
        if late {
            assert_eq!(
                h.buffer("main.rs"),
                "HashMap(HashMap)\r\n    HashMap(HashMap)\r\n"
            );
        }
        wait_for_text(&mut h, &both("HashMap", ""));
        h.type_text("K");
        assert_eq!(h.buffer("main.rs"), both("K", ""));
        h.keys("C-/ TAB");
        h.type_text("!");
        assert_eq!(h.buffer("main.rs"), both("HashMap", "!"));
    }
}

#[test]
fn a_server_snippet_selects_only_its_multiline_field() {
    let Some((mut h, server)) = harness() else {
        return;
    };
    init_lua(&mut h, "ned.opt.lsp.snippets = true");
    let item = snippet_item("HashMap", 22, "HashMap<${1:K,\nV}>", 10);
    let answer = format!("textDocument/completion=[{item}]");
    completion_buffer(&mut h, &server, &["--answer", &answer], &["    Ha", "zz"]);
    lua(
        &mut h,
        r#"ned.view.current():set_selections({{head = 16, mark = 14}, {head = 19, mark = 17}},
               {region = "active"})
           ned.kill.new("Key")"#,
    );
    h.keys("C-x SPC");
    complete(&mut h, "HashMap");
    h.keys("TAB C-y");
    wait_for_text(&mut h, &unimported("    HashMap<Key>\nzzKey"));
}

#[test]
fn a_late_import_joins_its_name_s_undo_step() {
    let Some((mut h, server)) = harness() else {
        return;
    };
    init_lua(&mut h, "ned.opt.lsp.snippets = true");
    let mut item = snippet_item("HashMap", 22, "HashMap<${1:K}>", 10);
    item["data"] = serde_json::json!(1);
    let answer = format!("textDocument/completion=[{item}]");
    let import = import_at(0);
    let args = [
        "--quiet", "--answer", &answer, "--answer", &import, "--stall", LATE,
    ];
    let b = completion_buffer(&mut h, &server, &args, &["    Ha"]);
    complete_at_end_of(&mut h, b, 10, "HashMap");
    h.keys("TAB");
    h.advance(Duration::from_millis(150));
    assert_eq!(h.buffer("main.rs"), unimported("    HashMap<K>"));
    wait_for_text(&mut h, &imported("<K>"));
    h.keys("C-/");
    wait_for_text(&mut h, &unimported("    Ha"));
    h.keys("C-S-/");
    h.settle();
    assert_eq!(
        h.buffer("main.rs"),
        imported("<K>"),
        "one step again: {:?}",
        h.echo()
    );
}

#[test]
fn a_late_import_stays_outside_snippet_fields_in_a_hidden_buffer() {
    let Some((mut h, server)) = harness() else {
        return;
    };
    init_lua(&mut h, "ned.opt.lsp.snippets = true");
    let item = serde_json::json!({
        "label": "HashMap", "insertTextFormat": 2, "data": 1,
        "insertText": "${1:HashMap}::new()$0",
    });
    let answer = format!("textDocument/completion=[{item}]");
    let import = import_at(10);
    let args = [
        "--quiet", "--answer", &answer, "--answer", &import, "--stall", LATE,
    ];
    completion_buffer(&mut h, &server, &args, &["Ha", "Ha"]);
    lua(&mut h, "ned.view.current():set_selections({12,15}, {primary=2})");
    complete(&mut h, "HashMap");
    h.keys("TAB");
    h.advance(Duration::from_millis(150));
    let both = |name: &str| format!("{name}::new()\n{name}::new()");
    assert_eq!(h.buffer("main.rs"), unimported(&both("HashMap")));
    lua(
        &mut h,
        "ned.view.current():set_buffer(ned.buffer.create{name='other'})",
    );
    wait_for_text(&mut h, &unimported(&format!("{IMPORT}{}", both("HashMap"))));
    lua(&mut h, "ned.view.current():set_buffer(ned.buffer.get('main.rs'))");
    h.type_text("Map");
    assert_eq!(
        h.buffer("main.rs"),
        unimported(&format!("{IMPORT}{}", both("Map")))
    );
}

#[test]
fn undo_restores_adjacent_snippet_fields_after_a_late_shared_import() {
    let Some((mut h, server)) = harness() else {
        return;
    };
    init_lua(&mut h, "ned.opt.lsp.snippets = true");
    let mut item = snippet_item("HashMap", 22, "HashMap<${1:K}${2:V}>", 10);
    item["data"] = serde_json::json!(1);
    let answer = format!("textDocument/completion=[{item}]");
    let import = import_at(0);
    let args = [
        "--quiet", "--answer", &answer, "--answer", &import, "--stall", LATE,
    ];
    completion_buffer(&mut h, &server, &args, &["    Ha", "    Ha"]);
    lua(&mut h, "ned.view.current():set_selections({16,23})");
    complete(&mut h, "HashMap");
    h.keys("TAB");
    h.advance(Duration::from_millis(150));
    let both = |fields: &str| unimported(&format!("    HashMap<{fields}>\n    HashMap<{fields}>"));
    assert_eq!(h.buffer("main.rs"), both("KV"));
    // The import moves both snippets within the expansion's own undo step.
    wait_for_text(&mut h, &format!("{IMPORT}{}", both("KV")));
    h.type_text("x");
    assert_eq!(h.buffer("main.rs"), format!("{IMPORT}{}", both("xV")));
    h.keys("C-/ TAB");
    h.type_text("y");
    assert_eq!(h.buffer("main.rs"), format!("{IMPORT}{}", both("Ky")));
}

/// Retyping the same name after undo doesn't restore the original completion.
#[test]
fn a_late_import_comes_only_to_the_name_it_belongs_to() {
    let put = |h: &mut Harness, b, range: std::ops::Range<usize>, text: &str| {
        h.update(|cx| cx.edit(b).and_then(|mut tx| tx.replace(range, text)))
            .expect("an edit");
        h.settle();
    };
    for (how, line) in [
        ("typed again", "HashMap"),
        ("longer after", "HashMaps"),
        ("typed into a new history", "HashMap"),
    ] {
        let Some((mut h, b)) = importing(&["--answer", &import_at(0), "--stall", LATE]) else {
            return;
        };
        h.keys("TAB");
        h.advance(Duration::from_millis(150));
        assert_eq!(h.buffer("main.rs"), unimported("    HashMap"));
        match how {
            "typed again" => {
                h.keys("C-/");
                h.type_text("shMap");
            }
            "typed into a new history" => {
                put(&mut h, b, 14..21, "");
                h.update(|cx| {
                    let buffer = cx.editor().buffers.get_mut(b);
                    buffer.expect("the buffer").restart_history();
                });
                put(&mut h, b, 14..14, "Hash");
                put(&mut h, b, 18..18, "Map");
            }
            _ => put(&mut h, b, 21..21, "s"),
        }
        let named = unimported(&format!("    {line}"));
        assert_eq!(h.buffer("main.rs"), named, "{how}");
        no_import_waits(&mut h);
        assert_eq!(h.buffer("main.rs"), named, "{how}");
    }
}

/// Inserting the import here would end the redo chain.
#[test]
fn a_late_import_after_an_undo_leaves_the_undo_history_alone() {
    for undo in [false, true] {
        let Some((mut h, _)) = importing(&["--answer", &import_at(0), "--stall", LATE]) else {
            return;
        };
        h.keys("TAB");
        h.advance(Duration::from_millis(150));
        h.type_text("::new");
        h.keys("C-/");
        assert_eq!(h.buffer("main.rs"), unimported("    HashMap"));
        no_import_waits(&mut h);
        assert_eq!(h.buffer("main.rs"), unimported("    HashMap"));
        let (key, line) = if undo {
            ("C-/", "    Ha")
        } else {
            ("C-S-/", "    HashMap::new")
        };
        h.keys(key);
        assert_eq!(h.buffer("main.rs"), unimported(line), "{key}");
    }
}

fn no_import_waits(h: &mut Harness) {
    let waits = |h: &Harness| {
        let tasks = h.core().live_tasks();
        tasks.iter().any(|(name, _)| &**name == "lsp.completion_import")
    };
    h.wait_for(|h| !waits(h), LIMIT).expect("the wait ends");
}

fn insert_above(h: &mut Harness, b: BufferId, text: &str) {
    h.update(|cx| {
        cx.edit(b)
            .and_then(|mut tx| tx.insert(0, text))
            .expect("an insertion")
    });
}

/// Once the server has seen the added lines, the import could refer to either version.
#[test]
fn a_late_import_is_never_put_on_a_wrong_line() {
    for sent in [false, true] {
        let Some((mut h, b)) = importing(&["--answer", &import_at(5), "--stall", LATE]) else {
            return;
        };
        h.keys("TAB");
        h.advance(Duration::from_millis(150));
        insert_above(&mut h, b, "// a\n// b\n");
        if sent {
            h.advance(Duration::from_millis(500));
            assert!(served(&mut h, b).is_some_and(|text| text.starts_with("// a")));
        }
        no_import_waits(&mut h);
        let blank = |n| "\n".repeat(n);
        let text = h.buffer("main.rs");
        if sent {
            assert_eq!(text, format!("// a\n// b\n{}    HashMap\n", blank(10)));
        } else {
            let expected = format!("// a\n// b\n{}{IMPORT}{}    HashMap\n", blank(5), blank(5));
            assert_eq!(text, expected);
        }
    }
}

#[test]
fn an_import_is_never_put_into_rewritten_lines() {
    let rewrite = |h: &mut Harness, b| {
        h.update(|cx| {
            cx.edit(b)
                .and_then(|mut tx| tx.replace(3..8, "use {\n    a,\n};\n"))
        })
        .expect("an edit");
    };
    let rewritten = |line: &str| format!("\n\n\nuse {{\n    a,\n}};\n\n\n    {line}\n");
    let Some((mut h, b)) = importing(&["--answer", &import_at(5), "--stall", LATE]) else {
        return;
    };
    h.keys("TAB");
    h.advance(Duration::from_millis(150));
    rewrite(&mut h, b);
    no_import_waits(&mut h);
    assert_eq!(h.buffer("main.rs"), rewritten("HashMap"));

    let at = serde_json::json!({ "line": 5, "character": 0 });
    let items = serde_json::json!([{ "label": "HashMap", "kind": 22,
        "additionalTextEdits": [{ "newText": IMPORT, "range": { "start": at, "end": at } }] }]);
    let Some((mut h, b)) = serving_items(&items, &["    Ha"]) else {
        return;
    };
    complete_at_end_of(&mut h, b, 10, "HashMap");
    rewrite(&mut h, b);
    h.keys("TAB");
    h.settle();
    assert_eq!(h.buffer("main.rs"), rewritten("Ha"));
}

/// Both items were computed against the same line, so combining inline edits can break its syntax.
#[test]
fn two_imports_share_a_place_only_as_whole_lines() {
    let head = r#"import a from "x""#;
    for (first, second, line, at_once) in [
        (", { bee }", ", { cee }", r#"import a, { bee } from "x""#, false),
        (
            "import bee\n",
            "import cee\n",
            "import cee\nimport bee\nimport a from \"x\"",
            true,
        ),
    ] {
        let at = if at_once { 0 } else { 8 };
        let answer = format!(
            "completionItem/resolve={}",
            item_with("bee", &inserting(first, at))
        );
        let items = serde_json::json!([
            { "label": "bee", "kind": 6, "data": 1 },
            item_with("cee", &inserting(second, at)),
        ]);
        let resolve = ["--answer", &answer, "--stall", LATE];
        let Some((mut h, b)) = completing_below(head, &items, &resolve, &["    be", "    ce"]) else {
            return;
        };
        complete_at_end_of(&mut h, b, 10, "bee");
        h.keys("TAB");
        h.advance(Duration::from_millis(150));
        complete_at_end_of(&mut h, b, 11, "cee");
        no_import_waits(&mut h);
        assert!(popup_open(&h));
        h.keys("TAB");
        h.settle();
        let name = if at_once { "cee" } else { "ce" };
        let below = unimported(&format!("    bee\n    {name}"));
        assert_eq!(h.buffer("main.rs"), format!("{line}{below}"));
    }
}

fn inserting(text: &str, character: u32) -> serde_json::Value {
    let at = serde_json::json!({ "line": 0, "character": character });
    serde_json::json!([{ "newText": text, "range": { "start": at, "end": at } }])
}

fn item_with(label: &str, edits: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({ "label": label, "kind": 22, "additionalTextEdits": edits })
}

fn completing_below(
    head: &str,
    items: &serde_json::Value,
    args: &[&str],
    lines: &[&str],
) -> Option<(Harness, BufferId)> {
    let (mut h, server) = harness()?;
    let answer = format!("textDocument/completion={items}");
    let args = [&["--quiet", "--answer", &answer], args].concat();
    let b = completion_buffer(&mut h, &server, &args, lines);
    insert_above(&mut h, b, head);
    Some((h, b))
}

#[test]
fn a_backwards_import_never_inserts_into_an_unrelated_line() {
    let head = "fn kept() {}";
    let item = item_with("HashMap", &serde_json::json!([text_edit(0, 6, 1, "use log;")]));
    let answer = format!("completionItem/resolve={item}");
    for items in [
        serde_json::json!([item]),
        serde_json::json!([{"label":"HashMap", "data":1}]),
    ] {
        let Some((mut h, b)) = completing_below(head, &items, &["--answer", &answer], &["    Ha"]) else {
            return;
        };
        complete_at_end_of(&mut h, b, 10, "HashMap");
        h.keys("TAB");
        h.settle();
        no_import_waits(&mut h);
        assert_eq!(
            h.buffer("main.rs"),
            format!("{head}{}", unimported("    HashMap"))
        );
    }
}

/// A resolve response can still use positions from when the server offered the item.
#[test]
fn an_import_respects_what_changed_while_the_popup_was_open() {
    let replacing = serde_json::json!({ "label": "HashMap", "additionalTextEdits": [{ "newText": "lib\n",
        "range": { "start": { "line": 2, "character": 0 }, "end": { "line": 4, "character": 0 } } }] });
    let replacing = format!("completionItem/resolve={replacing}");
    let blank = |n| "\n".repeat(n);
    for (answer, at, typed, text) in [
        (
            replacing,
            2,
            "x",
            format!("{}x{}    HashMap\n", blank(2), blank(8)),
        ),
        (
            import_at(5),
            0,
            "// a\n",
            format!("// a\n{}    HashMap\n", blank(10)),
        ),
        (
            import_at(0),
            0,
            "// a\n",
            format!("{IMPORT}// a\n{}    HashMap\n", blank(10)),
        ),
    ] {
        let Some((mut h, b)) = importing(&["--answer", &answer]) else {
            return;
        };
        h.update(|cx| cx.edit(b).and_then(|mut tx| tx.insert(at, typed)))
            .expect("an edit");
        h.type_text("s");
        h.keys("TAB");
        wait_for_text(&mut h, &text);
        no_import_waits(&mut h);
        assert_eq!(h.buffer("main.rs"), text, "{answer}");
    }
}

#[test]
fn an_import_for_another_file_name_is_left_out() {
    for open in [true, false] {
        let Some((mut h, b)) = importing(&["--answer", &import_at(0), "--stall", LATE]) else {
            return;
        };
        let accept = |h: &mut Harness| {
            h.keys("TAB");
            h.advance(Duration::from_millis(150));
        };
        if !open {
            accept(&mut h);
        }
        h.update(|cx| {
            let file = cx.editor().buffers.get(b).and_then(|b| b.file.as_ref());
            let path = file.expect("a file").path.with_file_name("other.rs");
            ned_core::files::visit::renamed(cx, b, path);
        });
        h.wait_for(|h| attached(h, b), LIMIT)
            .expect("the new name's server");
        if open {
            assert!(popup_open(&h));
            accept(&mut h);
        } else {
            // Match the old document's version in the new document.
            let end = unimported("    HashMap").len();
            h.update(|cx| cx.edit(b).and_then(|mut tx| tx.insert(end, "// z\n")))
                .expect("an edit");
            h.advance(Duration::from_millis(500));
        }
        no_import_waits(&mut h);
        let after = if open { "" } else { "// z\n" };
        assert_eq!(h.buffer("other.rs"), unimported("    HashMap") + after);
    }
}

#[test]
fn an_import_offered_by_an_earlier_server_process_is_left_out() {
    let Some((mut h, b)) = importing(&["--answer", &import_at(0)]) else {
        return;
    };
    let server = |h: &Harness| h.core().read(|r| server_for(r.editor(), b)).ok().flatten();
    let old = server(&h).expect("a server").status().generation;
    server(&h).expect("a server").restart();
    h.wait_for(
        |h| server(h).is_some_and(|s| s.status().generation > old && s.phase() == ServerPhase::Running),
        LIMIT,
    )
    .expect("the server runs again");
    served(&mut h, b).expect("the new process has the file");
    assert!(popup_open(&h));
    h.keys("TAB");
    wait_for_text(&mut h, &unimported("    HashMap"));
    let stats = request(&mut h, b, "ned-test/stats", serde_json::Value::Null);
    assert!(stats["requested"]["completionItem/resolve"].is_null(), "{stats}");
}

#[test]
fn a_postfix_completion_keeps_an_expression_edited_while_the_popup_was_open() {
    let items = serde_json::json!([{
        "label": "for", "textEdit": text_edit(10, 4, 12, "for item in items {}"),
    }]);
    let Some((mut h, b)) = serving_items(&items, &["    items.fo"]) else {
        return;
    };
    complete_at_end_of(&mut h, b, 10, "for");
    h.update(|cx| cx.edit(b).and_then(|mut tx| tx.insert(18, "_list")))
        .expect("an edit inside items");
    h.keys("TAB");
    h.settle();
    assert_eq!(h.buffer("main.rs"), unimported("    item_lists.fo"));
}

#[test]
fn a_postfix_completion_follows_indentation_but_not_a_new_receiver() {
    for (start, extra) in [(4, vec![]), (10, vec![text_edit(10, 4, 10, "")])] {
        let items = serde_json::json!([{
            "label": "for", "textEdit": text_edit(10, start, 12, "for it in items {}"),
            "additionalTextEdits": extra,
        }]);
        for (inserted, expected) in [
            ("other.", "    other.items.fo\n\titems.fo"),
            ("other.\t", "    other.\titems.fo\n\titems.fo"),
            ("other.\n  ", "    other.\n  items.fo\n\titems.fo"),
            ("\t", "    \tfor it in items {}\n\tfor it in items {}"),
        ] {
            let Some((mut h, b)) = serving_items(&items, &["    items.fo", "\titems.fo"]) else {
                return;
            };
            lua(&mut h, "ned.view.current():set_selections({22,32})");
            complete(&mut h, "for");
            h.update(|cx| cx.edit(b).and_then(|mut tx| tx.insert(14, inserted)))
                .expect("an edit immediately before items");
            h.keys("TAB");
            h.settle();
            assert_eq!(h.buffer("main.rs"), unimported(expected), "{start}, {inserted:?}");
        }
    }
}

#[test]
fn a_completion_cannot_replace_the_rest_of_a_line_with_an_invalid_range() {
    let items = serde_json::json!([{
        "label": "HashMap", "textEdit": text_edit(10, 4, 1000, "HashMap"),
        "additionalTextEdits": [text_edit(10, 8, 15, "")],
    }]);
    let Some((mut h, b)) = serving_items(&items, &["    Ha; // keep"]) else {
        return;
    };
    complete_at(&mut h, b, 16, "HashMap");
    h.keys("TAB");
    wait_for_text(&mut h, &unimported("    HashMap; // keep"));
}

#[test]
fn a_completion_with_invalid_imports_leaves_the_whole_import_block_alone() {
    let head = "use keep;";
    for edits in [
        serde_json::json!([text_edit(0, 0, 9, ""), text_edit(0, 4, 8, "other")]),
        serde_json::json!([text_edit(0, 0, 9, ""), text_edit(10, 4, 6, "other")]),
        serde_json::json!([text_edit(0, 0, 1000, "")]),
    ] {
        let item = item_with("HashMap", &edits);
        let answer = format!("completionItem/resolve={item}");
        for items in [
            serde_json::json!([item]),
            serde_json::json!([{"label":"HashMap", "data":1}]),
        ] {
            let Some((mut h, b)) = completing_below(head, &items, &["--answer", &answer], &["    Ha"]) else {
                return;
            };
            complete_at_end_of(&mut h, b, 10, "HashMap");
            h.keys("TAB");
            h.settle();
            no_import_waits(&mut h);
            assert_eq!(
                h.buffer("main.rs"),
                format!("{head}{}", unimported("    HashMap"))
            );
        }
    }
}

#[test]
fn a_completion_with_an_immediate_import_checks_the_file_name_too() {
    let head = "use keep;";
    let edits = serde_json::json!([text_edit(0, 0, 9, IMPORT)]);
    let items = serde_json::json!([item_with("HashMap", &edits)]);
    let Some((mut h, b)) = completing_below(head, &items, &[], &["    Ha"]) else {
        return;
    };
    complete_at_end_of(&mut h, b, 10, "HashMap");
    h.update(|cx| {
        let file = cx.editor().buffers.get(b).and_then(|b| b.file.as_ref());
        let path = file.expect("a file").path.with_file_name("other.rs");
        ned_core::files::visit::renamed(cx, b, path);
    });
    h.wait_for(|h| attached(h, b), LIMIT)
        .expect("the new name's server");
    assert!(popup_open(&h));
    h.keys("TAB");
    h.settle();
    assert_eq!(
        h.buffer("other.rs"),
        format!("{head}{}", unimported("    HashMap"))
    );
}
