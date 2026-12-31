// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Tests that need `ned-test-lsp` pass without running if the binary is missing.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use ned_app::headless::{Harness, HarnessOpts, ext};
use ned_base::{BufferId, CancelToken};
use ned_code::attach::server_for;
use ned_code::{inlay, lens};
use ned_core::TaskScope;
use ned_core::value::Value;
use ned_lsp::{RawJson, ServerPhase};
use ned_lua::Vm;
use serde_json::{Value as Json, json};

const LIMIT: Duration = Duration::from_secs(20);

const TEXT: &str =
    "fn main() {\n    let x = add(1, 2);\n}\n\nfn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n";

/// rust-analyzer's hints for `TEXT`.
fn hints() -> Json {
    json!([
        {"position": {"line": 1, "character": 9}, "label": ": i32", "kind": 1},
        {"position": {"line": 1, "character": 16}, "label": [{"value": "a"}, {"value": ":"}], "kind": 2,
         "paddingRight": true},
        {"position": {"line": 1, "character": 19}, "label": "b:", "kind": 2, "paddingRight": true},
    ])
}

fn lenses() -> Json {
    let line = |n: u32| json!({"start": {"line": n, "character": 0}, "end": {"line": n, "character": 2}});
    json!([
        {"range": line(0),
         "command": {"title": "▶\u{fe0e} Run", "command": "ned-test.run", "arguments": ["main"]}},
        {"range": line(0), "data": {"title": "Debug", "command": "ned-test.debug"}},
        {"range": line(4), "data": {"title": "3 references"}},
    ])
}

fn server_args() -> Vec<String> {
    vec![
        "--quiet".to_owned(),
        "--log-requests".to_owned(),
        "--capability".to_owned(),
        "inlayHintProvider=true".to_owned(),
        "--capability".to_owned(),
        r#"codeLensProvider={"resolveProvider":true}"#.to_owned(),
        "--capability".to_owned(),
        r#"executeCommandProvider={"commands":["ned-test.run","ned-test.debug","ned-test.lens"]}"#.to_owned(),
        "--answer".to_owned(),
        format!("textDocument/inlayHint={}", hints()),
        "--answer".to_owned(),
        format!("textDocument/codeLens={}", lenses()),
    ]
}

fn harness() -> Option<(Harness, String)> {
    let mut h = Harness::new(HarnessOpts {
        files: vec![
            ("src/main.rs".to_owned(), TEXT.to_owned()),
            (".project".to_owned(), String::new()),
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

fn lua(h: &mut Harness, source: &str) -> Value {
    let source = source.to_owned();
    h.run("annotations.lua", move |core| async move {
        let vm = Vm::of(&core).expect("the editor has a VM");
        vm.eval(&core, "annotations.lua", &source)
    })
    .expect("the evaluation ran")
    .unwrap_or_else(|err| panic!("{err}"))
}

/// Later answers override the fake server's defaults.
fn attach(h: &mut Harness, server: &str, extra: &[String]) -> BufferId {
    let cmd: Vec<String> = std::iter::once(server.to_owned())
        .chain(server_args())
        .chain(extra.iter().cloned())
        .map(|arg| format!("{arg:?}"))
        .collect();
    lua(
        h,
        &format!(
            "ned.lsp.register {{ name = 'fake', modes = {{ 'rust' }}, cmd = {{ {} }} }}
             ned.lsp.enable(true)",
            cmd.join(", ")
        ),
    );
    h.keys("C-x C-f");
    h.type_text("src/main.rs");
    h.keys("RET");
    let b = h
        .update(|cx| cx.editor().buffers.by_name("main.rs"))
        .expect("the file's buffer");
    h.wait_for(|h| attached(h, b), LIMIT)
        .expect("the server attaches");
    request(h, b, "ned-test/stats", Json::Null);
    b
}

fn attached(h: &Harness, b: BufferId) -> bool {
    h.core()
        .read(|r| server_for(r.editor(), b).is_some())
        .unwrap_or(false)
}

fn request(h: &mut Harness, b: BufferId, method: &str, params: Json) -> Json {
    let slot: Rc<RefCell<Option<Result<Json, String>>>> = Rc::new(RefCell::new(None));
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

fn received(h: &mut Harness, b: BufferId, method: &str) -> Vec<Json> {
    let all = request(h, b, "ned-test/requests", Json::Null);
    all.as_array()
        .map(|all| {
            all.iter()
                .filter(|r| r["method"] == method)
                .map(|r| r["params"].clone())
                .collect()
        })
        .unwrap_or_default()
}

fn wait_received(h: &mut Harness, b: BufferId, method: &str, count: usize) -> Vec<Json> {
    for _ in 0..400 {
        let found = received(h, b, method);
        if found.len() >= count {
            return found;
        }
        h.settle();
        pause(h, 25);
    }
    panic!("{method}: fewer than {count} requests; {}", h.screen());
}

fn pause(h: &mut Harness, ms: u64) {
    let _ = h.wait_for(|_| false, Duration::from_millis(ms));
}

fn shown(h: &mut Harness, b: BufferId) -> Vec<(usize, String)> {
    h.update(|cx| inlay::shown(cx.editor(), b))
}

fn rows(h: &mut Harness, b: BufferId) -> Vec<(u32, String)> {
    h.update(|cx| lens::rows(cx.editor(), b))
}

/// `settle` advances editor timers. `pause` gives the server process wall-clock time.
fn wait(h: &mut Harness, what: &str, ready: impl Fn(&mut Harness) -> bool) {
    for _ in 0..400 {
        h.settle();
        if ready(h) {
            return;
        }
        pause(h, 25);
    }
    panic!("timed out waiting for {what}:\n{}", h.screen());
}

fn executed(h: &mut Harness, b: BufferId) -> Vec<String> {
    received(h, b, "workspace/executeCommand")
        .iter()
        .filter_map(|p| p["command"].as_str().map(str::to_owned))
        .collect()
}

#[test]
fn copy_and_save_skip_inlay_hints() {
    let Some((mut h, server)) = harness() else {
        return;
    };
    lua(&mut h, "ned.opt.lsp.inlay_hints = true");
    let b = attach(&mut h, &server, &[]);
    wait(&mut h, "inlay hints", |h| !shown(h, b).is_empty());
    h.keys("M-< C-n");
    h.keys("C-a C-SPC C-e M-w M-> C-y");
    h.settle();
    let copied = format!("{TEXT}    let x = add(1, 2);");
    assert_eq!(h.buffer("main.rs"), copied);
    h.keys("C-x C-s");
    h.settle();
    let copied = format!("{copied}\n");
    let saved = h.fixture().read("src/main.rs").expect("the file");
    assert_eq!(saved, copied, "the hints are not saved");
    assert!(!shown(&mut h, b).is_empty(), "the hints still show");
}

fn wait_restarted(h: &mut Harness, b: BufferId) {
    h.wait_for(
        |h| {
            h.core()
                .read(|r| {
                    server_for(r.editor(), b).is_some_and(|s| {
                        let status = s.status();
                        status.generation == 2 && status.phase == ServerPhase::Running
                    })
                })
                .unwrap_or(false)
        },
        LIMIT,
    )
    .expect("the server runs again");
}

#[test]
fn a_rust_runnable_offers_to_save_and_runs_in_the_source_directory() {
    let Some((mut h, server)) = harness() else {
        return;
    };
    for (name, value) in ned_platform::test_tools::posix_shell_vars() {
        h.core().services().env.set_user_var(name, Some(value));
    }
    let lens = json!([{
        "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 2}},
        "command": {"title": "Run", "command": "rust-analyzer.runSingle",
                    "arguments": [{"kind": "shell", "args": {"program": "cat", "args": ["main.rs"]}}]}
    }, {
        "range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 2}},
        "command": {"title": "Update Expect", "command": "rust-analyzer.runSingle",
                    "arguments": [{"kind": "cargo", "args": {"cargoArgs": ["test"]},
                                   "environment": {"UPDATE_EXPECT": "1"}}]}
    }]);
    let b = attach(
        &mut h,
        &server,
        &["--answer".into(), format!("textDocument/codeLens={lens}")],
    );
    let caps = request(&mut h, b, "ned-test/clientCapabilities", Json::Null);
    assert_eq!(
        caps["experimental"]["commands"]["commands"],
        json!(["rust-analyzer.runSingle", "rust-analyzer.showReferences"])
    );
    h.type_text(" ");
    lua(&mut h, "ned.opt.lsp.code_lens = true");
    wait(&mut h, "the run lens", |h| rows(h, b).len() == 1);
    h.keys("M-x").type_text("lsp.code_lens_run").keys("RET");
    wait(&mut h, "the save question", |h| {
        h.update(|cx| {
            let ed = cx.editor();
            let (id, prompt) = ed.prompts.iter().last()?;
            let buffer = prompt.buffer;
            ed.flush(buffer);
            ned_core::prompt::buffer::label(ed, id)
        })
        .is_some_and(|label| label.starts_with("Save file "))
    });
    h.keys("y");
    wait(&mut h, "the saved file read from src", |h| {
        h.update(|cx| cx.editor().buffers.by_name("compile: project").is_some())
            && h.buffer("compile: project").contains("\n fn main() {")
    });
}

#[test]
fn quit_still_stops_a_lens_command_after_input_resumes() {
    let Some((mut h, server)) = harness() else {
        return;
    };
    lua(&mut h, "ned.opt.lsp.code_lens = true");
    let hold = [
        "--hold".to_owned(),
        format!("workspace/executeCommand={}", h.path("release").display()),
    ];
    let b = attach(&mut h, &server, &hold);
    wait(&mut h, "the lens rows", |h| rows(h, b).len() == 2);
    h.keys("M-< C-n C-n C-n C-n");
    h.keys("M-x");
    h.type_text("lsp.code_lens_run");
    h.keys("RET");
    wait_received(&mut h, b, "workspace/executeCommand", 1);
    h.advance(Duration::from_millis(250));
    assert!(h.core().activity().gate_open);
    assert!(!h.core().activity().gate_idle);
    h.interrupt();
    assert!(h.core().activity().gate_idle, "the lens command is still running");
    wait(&mut h, "the server to receive the cancellation", |h| {
        request(h, b, "ned-test/stats", Json::Null)["cancelled"] == 1
    });
}

/// Old lens rows stay visible during restart, but their commands belong to the old process.
#[test]
fn a_lens_of_an_ended_connection_runs_nothing() {
    let Some((mut h, server)) = harness() else {
        return;
    };
    lua(&mut h, "ned.opt.lsp.code_lens = true");
    h.fixture().write("release", "").unwrap();
    let hold = [
        "--hold".to_owned(),
        format!("textDocument/codeLens={}", h.path("release").display()),
    ];
    let b = attach(&mut h, &server, &hold);
    wait(&mut h, "the lens rows", |h| rows(h, b).len() == 2);
    #[expect(
        clippy::disallowed_methods,
        reason = "the test thread changes its private fixture"
    )]
    std::fs::remove_file(h.path("release")).unwrap();
    h.keys("M-< C-n C-n C-n C-n");
    h.keys("M-x");
    h.type_text("lsp.restart");
    h.keys("RET");
    wait_restarted(&mut h, b);
    assert_eq!(
        rows(&mut h, b).len(),
        2,
        "the old rows stay until the new ones come"
    );
    h.keys("M-x");
    h.type_text("lsp.code_lens_run");
    h.keys("RET");
    h.wait_for(|h| h.core().activity().gate_idle, LIMIT)
        .expect("the command ended");
    assert!(executed(&mut h, b).is_empty(), "the old process's command");
    h.fixture().write("release", "").unwrap();
    wait_received(&mut h, b, "codeLens/resolve", 2);
    h.wait_for(
        |h| {
            !h.core()
                .live_tasks()
                .iter()
                .any(|(name, _)| name.as_ref() == "lsp.code_lens")
        },
        LIMIT,
    )
    .expect("new rows drawn");
    h.keys("M-x");
    h.type_text("lsp.code_lens_run");
    h.keys("RET");
    wait(&mut h, "the new lens run", |h| {
        executed(h, b) == ["ned-test.lens"]
    });
}

const FULL: &str = "textDocument/semanticTokens/full";
const DELTA: &str = "textDocument/semanticTokens/full/delta";

fn syntax_at(h: &Harness, b: BufferId, at: usize) -> Option<&'static str> {
    h.core()
        .read(|r| {
            ned_core::syntax::decorator::highlights(r.editor(), b, at..at + 1)
                .first()
                .map(|(_, name)| *name)
        })
        .expect("free")
}

fn token_base(h: &mut Harness, server: &str) -> BufferId {
    let b = attach(
        h,
        server,
        &[
            "--semantic-tokens".into(),
            "--answer".into(),
            format!(r#"{FULL}={{"resultId":"base","data":[1,8,1,1,2]}}"#),
            "--answer".into(),
            format!(r#"{DELTA}={{"edits":[{{"start":9999,"deleteCount":1}}]}}"#),
        ],
    );
    let at = TEXT.find("x =").expect("x");
    h.wait_for(|h| syntax_at(h, b, at) == Some("syntax-function-name"), LIMIT)
        .expect("full result");
    b
}

#[test]
fn semantic_tokens_start_with_a_fresh_base_on_each_connection() {
    let Some((mut h, server)) = harness() else { return };
    let b = token_base(&mut h, &server);
    h.keys("M-x").type_text("lsp.restart").keys("RET");
    wait_restarted(&mut h, b);
    wait_received(&mut h, b, FULL, 1);
    assert!(received(&mut h, b, DELTA).is_empty());
}

#[test]
fn semantic_tokens_recover_from_an_invalid_delta() {
    let Some((mut h, server)) = harness() else { return };
    let b = token_base(&mut h, &server);
    let at = TEXT.find("x =").expect("x");
    request(
        &mut h,
        b,
        "ned-test/ask",
        json!({"method":"workspace/semanticTokens/refresh","params":null}),
    );
    let delta = wait_received(&mut h, b, DELTA, 1);
    assert_eq!(delta[0]["previousResultId"], "base");
    wait_received(&mut h, b, FULL, 2);
    assert_eq!(syntax_at(&h, b, at), Some("syntax-function-name"));
}
