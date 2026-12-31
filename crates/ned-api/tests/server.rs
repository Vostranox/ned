// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! These headless tests use real socket connections.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the test thread prepares files and waits for the editor"
)]

use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use ned_api::methods::from_json;
use ned_app::headless::ext::api;
use ned_app::headless::{Harness, HarnessOpts};
use ned_base::{FrameId, WireId};
use ned_core::value::Value;
use ned_core::view::frame::WindowSink;
use ned_platform::fs::{Bytes, DirEntry, SaveRequest, SavedFile, Stat, Vfs};
use ned_platform::ipc::Endpoint;
use serde_json::json;

fn started(files: &[(&str, &str)]) -> (Harness, Value) {
    started_in(files, HarnessOpts::default().rows)
}

fn started_in(files: &[(&str, &str)], rows: u16) -> (Harness, Value) {
    let mut h = Harness::new(HarnessOpts {
        services: api::services(),
        files: files
            .iter()
            .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
            .collect(),
        rows,
        ..HarnessOpts::default()
    })
    .expect("the harness starts");
    let server = api::call(&mut h, "start", Vec::new()).expect("the server starts");
    (h, server)
}

fn field(value: &Value, key: &str) -> Value {
    match value {
        Value::Map(map) => map.get(key).cloned().unwrap_or(Value::Nil),
        _ => Value::Nil,
    }
}

fn text(value: &Value) -> String {
    value.as_str().map(str::to_owned).unwrap_or_default()
}

fn spec(fields: serde_json::Value) -> Value {
    from_json(&fields)
}

fn client(h: &mut Harness, class: &str) -> Value {
    client_with(h, json!({ "class": class }))
}

fn client_with(h: &mut Harness, fields: serde_json::Value) -> Value {
    api::call(h, "client", vec![spec(fields)]).expect("the client connects")
}

fn attempt(h: &mut Harness, client: &Value, method: &str, params: serde_json::Value) -> Value {
    api::call(
        h,
        "try",
        vec![client.clone(), Value::Str(Arc::from(method)), from_json(&params)],
    )
    .expect("the call is answered")
}

fn ok(h: &mut Harness, client: &Value, method: &str, params: serde_json::Value) -> Value {
    let outcome = attempt(h, client, method, params);
    assert!(
        matches!(field(&outcome, "error"), Value::Nil),
        "{method} failed: {outcome:?}"
    );
    field(&outcome, "result")
}

fn screen_shows(h: &mut Harness, text: &str) -> bool {
    api::call(
        h,
        "wait_screen",
        vec![Value::Str(Arc::from(text)), Value::Int(5000)],
    ) == Ok(Value::Bool(true))
}

fn asked(h: &mut Harness, text: &str) -> bool {
    screen_shows(h, text)
}

fn offered(h: &mut Harness, choices: &str) -> bool {
    let shows = |h: &Harness| {
        let screen: String = h.screen().split_whitespace().collect();
        screen.contains(&format!("[{choices}]"))
    };
    h.wait_for(|h| shows(h), std::time::Duration::from_secs(5))
        .is_ok()
}

fn refused(h: &mut Harness, client: &Value, method: &str, params: serde_json::Value) -> String {
    let outcome = attempt(h, client, method, params);
    text(&field(&field(&outcome, "error"), "kind"))
}

fn send(h: &mut Harness, client: &Value, method: &str, params: serde_json::Value) -> Value {
    api::call(
        h,
        "send",
        vec![client.clone(), Value::Str(Arc::from(method)), from_json(&params)],
    )
    .expect("sent")
}

fn waiting(h: &mut Harness, pending: &Value) -> bool {
    matches!(api::call(h, "poll", vec![pending.clone()]), Ok(Value::Nil))
}

/// The server reads frames in order and answers ping outside the command queue. Its reply means
/// the cancellation reached the server before we advance the running command's clock.
fn cancel_command(h: &mut Harness, client: &Value, pending: Value) {
    api::call(h, "cancel", vec![pending]).expect("cancelled");
    ok(h, client, "ping", json!({}));
}

fn answer(h: &mut Harness, choice: &str) {
    h.keys("M-x");
    h.type_text("notify.act");
    h.keys("RET");
    h.type_text(choice);
    h.keys("RET");
}

fn revision(h: &mut Harness, client: &Value, path: &str) -> i64 {
    match field(&ok(h, client, "buffer.read", json!({ "path": path })), "revision") {
        Value::Int(revision) => revision,
        other => panic!("a revision: {other:?}"),
    }
}

fn audited(h: &mut Harness) -> Vec<String> {
    let Ok(Value::List(audit)) = api::call(h, "audit", Vec::new()) else {
        panic!("an audit log");
    };
    audit
        .iter()
        .map(|e| format!("{}: {}", text(&field(e, "method")), text(&field(e, "decision"))))
        .collect()
}

fn register_commands(h: &mut Harness) {
    h.update(|cx| {
        let unit = cx.editor().units.open("test");
        let mut reg = ned_core::registry::Registrar::new(cx.editor(), unit, ned_core::OwnerClass::Base);
        let mut slow = ned_core::CommandDef::anywhere(
            "test.slow",
            "Waits, then inserts S.",
            ned_core::Handler::Async(slow),
        );
        slow.flags |= ned_core::CmdFlags::AGENT_SAFE;
        reg.command(slow).expect("registered");
        let mut patient = ned_core::CommandDef::anywhere(
            "test.patient",
            "Waits for its token, then says so.",
            ned_core::Handler::Async(patient),
        );
        patient.flags |= ned_core::CmdFlags::AGENT_SAFE;
        reg.command(patient).expect("registered");
        type Inserts =
            fn(&mut ned_core::Cx<'_>, &ned_core::Invocation, &ned_core::command::Args) -> ned_core::CmdResult;
        let inserts: [(&str, Inserts, bool); 3] = [
            ("test.fast", fast, true),
            ("test.last", last, true),
            ("test.unsafe", unsafe_command, false),
        ];
        for (name, handler, safe) in inserts {
            let mut def =
                ned_core::CommandDef::anywhere(name, "Inserts a letter.", ned_core::Handler::Sync(handler));
            if safe {
                def.flags |= ned_core::CmdFlags::AGENT_SAFE;
            }
            reg.command(def).expect("registered");
        }
    });
}

#[test]
fn reads_and_edits_go_through_the_batch_view_and_the_revision() {
    let (mut h, _) = started(&[("notes.txt", "one\ntwo\nthree\n")]);
    let user = client(&mut h, "user");
    let path = h.path("notes.txt").display().to_string();
    ok(&mut h, &user, "file.open", json!({ "path": path }));
    let read = ok(&mut h, &user, "buffer.read", json!({ "path": path }));
    assert_eq!(text(&field(&read, "text")), "one\ntwo\nthree\n");
    assert_eq!(field(&read, "line_count"), Value::Int(3));
    let Value::Int(revision) = field(&read, "revision") else {
        panic!("a revision: {read:?}");
    };
    let part = ok(
        &mut h,
        &user,
        "buffer.read",
        json!({ "path": path, "start_line": 1, "end_line": 2 }),
    );
    assert_eq!(text(&field(&part, "text")), "two\n");
    let edit = json!({
        "path": path,
        "base_revision": revision,
        "edits": [{ "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 3 } },
                    "text": "ONE" }],
    });
    let edited = ok(&mut h, &user, "buffer.edit", edit.clone());
    assert_eq!(field(&edited, "revision"), Value::Int(revision + 1));
    assert!(
        h.buffer("notes.txt").starts_with("ONE\ntwo"),
        "{}",
        h.buffer("notes.txt")
    );
    assert_eq!(
        refused(&mut h, &user, "buffer.edit", edit),
        "conflict",
        "a stale revision"
    );
    let listed = ok(&mut h, &user, "buffer.list", json!({ "modified": true }));
    let Value::List(buffers) = field(&listed, "buffers") else {
        panic!("a list: {listed:?}");
    };
    assert!(buffers.iter().any(|b| text(&field(b, "name")) == "notes.txt"));
    assert_eq!(
        refused(&mut h, &user, "buffer.read", json!({ "path": "/no/such/file" })),
        "not_found"
    );
}

#[test]
fn agents_get_no_lua_and_no_askpass_and_jobs_only_their_methods() {
    let (mut h, _) = started(&[]);
    let user = client(&mut h, "user");
    let value = ok(&mut h, &user, "lua.eval", json!({ "code": "return 40 + 2" }));
    assert_eq!(field(&value, "value"), Value::Int(42));
    let agent = client(&mut h, "agent");
    let init = ok(&mut h, &agent, "initialize", json!({}));
    let Value::List(methods) = field(&init, "methods") else {
        panic!("missing method list");
    };
    assert!(
        !methods
            .iter()
            .any(|name| name.as_str() == Some("$/restart_display"))
    );
    assert_eq!(
        text(&field(&field(&init, "caller"), "class")),
        "agent",
        "the token narrows"
    );
    assert_eq!(field(&field(&init, "capabilities"), "lua"), Value::Bool(false));
    assert_eq!(
        refused(&mut h, &agent, "lua.eval", json!({ "code": "return 1" })),
        "permission_denied"
    );
    assert_eq!(
        refused(&mut h, &agent, "askpass.read", json!({ "prompt": "Password: " })),
        "permission_denied"
    );
    ok(&mut h, &agent, "buffer.list", json!({}));
    let job = client(&mut h, "job");
    for caller in [&agent, &job] {
        assert_eq!(
            refused(&mut h, caller, "$/restart_display", json!({})),
            "permission_denied"
        );
    }
    assert_eq!(
        refused(&mut h, &job, "buffer.list", json!({})),
        "permission_denied"
    );
    assert_eq!(
        refused(&mut h, &job, "events.subscribe", json!({})),
        "permission_denied"
    );
    ok(&mut h, &job, "ping", json!({}));
}

#[test]
fn an_agents_edit_waits_for_the_user_and_is_audited() {
    let (mut h, _) = started(&[("a.txt", "abc\n")]);
    // Override the default review policy to exercise the permission prompt.
    h.update(|cx| {
        ned_api::server::server(cx.editor())
            .expect("the server")
            .policies()
            .set(
                "agent",
                "buffer.edit",
                Some(ned_api::server::policy::Policy::Prompt),
            );
    });
    let user = client(&mut h, "user");
    let path = h.path("a.txt").display().to_string();
    ok(
        &mut h,
        &user,
        "file.open",
        json!({ "path": path, "focus": false }),
    );
    let agent = client(&mut h, "agent");
    let edit = |revision: i64| {
        json!({
            "path": path,
            "base_revision": revision,
            "edits": [{ "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } },
                        "text": "A" }],
        })
    };
    let unversioned = json!({ "path": path, "edits": [] });
    assert_eq!(
        refused(&mut h, &agent, "buffer.edit", unversioned),
        "invalid_argument",
        "an agent's edit says what it is against"
    );
    let base = revision(&mut h, &user, &path);
    let pending = send(&mut h, &agent, "buffer.edit", edit(base));
    assert!(asked(&mut h, "wants buffer.edit a.txt"), "{}", h.screen());
    assert!(waiting(&mut h, &pending), "it asks first");
    h.type_text("yes it");
    assert!(waiting(&mut h, &pending), "typing answers nothing");
    assert_eq!(h.buffer("scratch"), "yes it", "no key is taken");
    assert!(
        asked(&mut h, "wants buffer.edit a.txt"),
        "it shows while it waits: {}",
        h.screen()
    );
    answer(&mut h, "allow");
    let done = api::call(&mut h, "wait", vec![pending]).expect("answered");
    assert!(matches!(field(&done, "error"), Value::Nil), "{done:?}");
    assert!(h.buffer("a.txt").starts_with("Abc"));
    let base = revision(&mut h, &user, &path);
    let pending = send(&mut h, &agent, "buffer.edit", edit(base));
    assert!(asked(&mut h, "wants buffer.edit"));
    answer(&mut h, "deny");
    let denied = api::call(&mut h, "wait", vec![pending]).expect("answered");
    assert_eq!(
        text(&field(&field(&denied, "error"), "kind")),
        "permission_denied"
    );
    let decisions = audited(&mut h);
    assert!(
        decisions.contains(&"buffer.edit: allowed by the user".to_owned()),
        "{decisions:?}"
    );
    assert!(
        decisions.contains(&"buffer.edit: refused: permission_denied".to_owned()),
        "{decisions:?}"
    );
}

#[test]
fn a_permission_question_leaves_no_parameters_in_messages() {
    for toasts in [false, true] {
        let (mut h, _) = started(&[]);
        let user = client(&mut h, "user");
        let set = format!("ned.opt.notify.toasts = {toasts}");
        ok(&mut h, &user, "lua.eval", json!({ "code": set }));
        let agent = client(&mut h, "agent");
        let pending = send(&mut h, &agent, "kill.new", json!({ "text": "hunter2" }));
        assert!(
            asked(&mut h, "hunter2"),
            "the question shows them: {}",
            h.screen()
        );
        answer(&mut h, "allow");
        let done = api::call(&mut h, "wait", vec![pending]).expect("answered");
        assert!(matches!(field(&done, "error"), Value::Nil), "{done:?}");
        let logged = h.update(|cx| {
            let lines = cx.editor().messages.lines();
            lines.map(|line| line.to_string()).collect::<Vec<_>>()
        });
        assert!(logged.iter().all(|line| !line.contains("hunter2")), "{logged:?}");
        assert!(
            logged
                .iter()
                .any(|line| line.starts_with("agent") && line.ends_with(" wants kill.new")),
            "the caller and the method stay: {logged:?}"
        );
    }
}

#[test]
fn an_agents_commands_are_audited_and_always_allows_that_command_for_its_session() {
    let (mut h, _) = started(&[]);
    register_commands(&mut h);
    let agent = client_with(&mut h, json!({ "class": "agent", "session": 7 }));
    ok(&mut h, &agent, "command.run", json!({ "name": "test.fast" }));
    let pending = send(&mut h, &agent, "command.run", json!({ "name": "test.unsafe" }));
    assert!(asked(&mut h, "wants command.run test.unsafe"));
    answer(&mut h, "always");
    let done = api::call(&mut h, "wait", vec![pending]).expect("answered");
    assert!(matches!(field(&done, "error"), Value::Nil), "{done:?}");
    // `ned` opens a connection per command: the allowance is the session's.
    let again = client_with(&mut h, json!({ "class": "agent", "session": 7 }));
    ok(&mut h, &again, "command.run", json!({ "name": "test.unsafe" }));
    assert_eq!(h.buffer("scratch"), "FUU");
    let other = client_with(&mut h, json!({ "class": "agent", "session": 8 }));
    let pending = send(&mut h, &other, "command.run", json!({ "name": "test.unsafe" }));
    assert!(
        asked(&mut h, "wants command.run test.unsafe"),
        "another session is asked"
    );
    answer(&mut h, "deny");
    api::call(&mut h, "wait", vec![pending]).expect("answered");
    let decisions = audited(&mut h);
    for expected in [
        "command.run: allowed",
        "command.run test.unsafe: allowed by the user",
        "command.run test.unsafe: allowed",
        "command.run test.unsafe: refused: permission_denied",
    ] {
        assert!(
            decisions.contains(&expected.to_owned()),
            "{expected}: {decisions:?}"
        );
    }
}

fn edit_buffer(h: &mut Harness, name: &str, text: &str) {
    h.update(|cx| {
        let b = cx.editor().buffers.by_name(name).expect("the buffer");
        cx.edit(b).and_then(|mut tx| tx.insert(0, text)).expect("edited");
    });
}

#[test]
fn closing_a_saved_git_message_asks_and_releases_the_editor() {
    let (mut h, _) = started(&[("COMMIT_EDITMSG", "\n# commit\n")]);
    let user = client(&mut h, "user");
    let path = h.path("COMMIT_EDITMSG");
    let pending = send(&mut h, &user, "editor.wait", json!({ "path": path }));
    api::call(&mut h, "wait_session", vec![Value::Int(5000)]).expect("a session");
    edit_buffer(&mut h, "COMMIT_EDITMSG", "A saved message");
    h.keys("C-x C-s").settle();
    h.keys("C-x C-c").settle();
    assert!(
        asked(&mut h, "Git is waiting for COMMIT_EDITMSG"),
        "{}",
        h.screen()
    );
    h.keys("n").settle();
    h.keys("M-x buffer.kill_current RET").settle();
    assert!(
        asked(&mut h, "Git is waiting for COMMIT_EDITMSG"),
        "{}",
        h.screen()
    );
    h.keys("y");
    let done = api::call(&mut h, "wait", vec![pending]).expect("answered");
    assert_eq!(text(&field(&field(&done, "result"), "status")), "done");
}

#[test]
fn a_kill_answer_does_not_discard_intervening_edits() {
    let (mut h, _) = started(&[("notes", "first\n")]);
    let user = client(&mut h, "user");
    let path = h.path("notes");
    let pending = send(&mut h, &user, "editor.wait", json!({ "path": path }));
    api::call(&mut h, "wait_session", vec![Value::Int(5000)]).expect("a session");
    h.keys("M-x buffer.kill_current RET").settle();
    assert!(asked(&mut h, "waiting for notes"));
    edit_buffer(&mut h, "notes", "later ");
    h.keys("y").settle();
    assert!(asked(&mut h, "modified"), "{}", h.screen());
    h.keys("n").settle();
    assert_eq!(h.buffer("notes"), "later first\n");
    assert!(in_session(&h, "notes"));
    h.keys("C-c C-k");
    api::call(&mut h, "wait", vec![pending]).expect("cancelled");
}

#[test]
fn replacing_a_saved_file_cancels_its_earlier_waiter() {
    let (mut h, _) = started(&[("notes", "first\n")]);
    let (first, second) = (client(&mut h, "user"), client(&mut h, "user"));
    let path = h.path("notes");
    let earlier = send(&mut h, &first, "editor.wait", json!({ "path": path }));
    api::call(&mut h, "wait_session", vec![Value::Int(5000)]).expect("first edit");
    edit_buffer(&mut h, "notes", "saved ");
    h.keys("C-x C-s").settle();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "saved first\n");
    std::fs::write(&path, "replacement\n").unwrap();
    let later = send(&mut h, &second, "editor.wait", json!({ "path": path }));
    let done = api::call(&mut h, "wait", vec![earlier]).expect("first reply");
    assert_eq!(text(&field(&field(&done, "result"), "status")), "cancelled");
    api::call(&mut h, "wait_session", vec![Value::Int(5000)]).expect("second edit");
    assert_eq!(h.buffer("notes"), "replacement\n");
    h.keys("C-c C-k");
    api::call(&mut h, "wait", vec![later]).expect("cancelled");
}

#[test]
fn a_cancelled_session_drops_its_edits_and_the_next_one_reads_the_file_again() {
    let (mut h, _) = started(&[("COMMIT_EDITMSG", "\n# Please enter the commit message\n")]);
    let user = client(&mut h, "user");
    let file = h.path("COMMIT_EDITMSG");
    let path = file.display().to_string();
    let pending = send(&mut h, &user, "editor.wait", json!({ "path": path }));
    api::call(&mut h, "wait_session", vec![Value::Int(5000)]).expect("a session");
    edit_buffer(&mut h, "COMMIT_EDITMSG", "Draft I abandoned");
    h.keys("C-c C-k");
    let cancelled = api::call(&mut h, "wait", vec![pending]).expect("answered");
    assert_eq!(text(&field(&field(&cancelled, "result"), "status")), "cancelled");
    let gone = h.update(|cx| cx.editor().buffers.by_name("COMMIT_EDITMSG").is_none());
    assert!(gone, "the session's buffer goes with its edits");
    let next = "\n# Please enter the commit message for your changes.\n# The next commit\n";
    std::fs::write(&file, next).expect("written");
    let pending = send(&mut h, &user, "editor.wait", json!({ "path": path }));
    api::call(&mut h, "wait_session", vec![Value::Int(5000)]).expect("a session");
    // Message mode adds a blank line before Git's comments.
    assert_eq!(h.buffer("COMMIT_EDITMSG"), format!("\n{next}"));
    h.keys("C-c C-c");
    let done = api::call(&mut h, "wait", vec![pending]).expect("answered");
    assert_eq!(text(&field(&field(&done, "result"), "status")), "done");
    let written = std::fs::read_to_string(&file).expect("read");
    assert!(!written.contains("Draft I abandoned"), "{written}");
}

#[test]
fn a_session_on_a_stale_buffer_reads_the_file_again_once_the_user_agrees() {
    let (mut h, _) = started(&[("COMMIT_EDITMSG", "\n# first\n")]);
    let file = h.path("COMMIT_EDITMSG");
    let path = file.display().to_string();
    let leaving = client(&mut h, "user");
    let pending = send(&mut h, &leaving, "editor.wait", json!({ "path": path }));
    api::call(&mut h, "wait_session", vec![Value::Int(5000)]).expect("a session");
    edit_buffer(&mut h, "COMMIT_EDITMSG", "kept ");
    api::call(&mut h, "close", vec![leaving]).expect("closed");
    h.wait_for(
        |h| !in_session(h, "COMMIT_EDITMSG"),
        std::time::Duration::from_secs(5),
    )
    .expect("the session ends with its caller");
    drop(pending);
    assert!(
        h.buffer("COMMIT_EDITMSG").starts_with("kept "),
        "a caller that left keeps the edits"
    );
    let next = "\n# Please enter the commit message for your changes.\n# second commit, longer\n";
    std::fs::write(&file, next).expect("written");
    let user = client(&mut h, "user");
    let pending = send(&mut h, &user, "editor.wait", json!({ "path": path }));
    assert!(screen_shows(&mut h, "changed on disk"), "{}", h.screen());
    h.keys("y");
    api::call(&mut h, "wait_session", vec![Value::Int(5000)]).expect("a session");
    // Message mode adds a blank line before Git's comments.
    assert_eq!(h.buffer("COMMIT_EDITMSG"), format!("\n{next}"));
    h.keys("C-c C-k");
    api::call(&mut h, "wait", vec![pending]).expect("answered");
}

#[test]
fn an_agents_session_on_a_stale_buffer_asks_without_taking_a_key() {
    let (mut h, _) = started(&[("notes", "first\n")]);
    let user = client(&mut h, "user");
    let file = h.path("notes");
    ok(
        &mut h,
        &user,
        "file.open",
        json!({ "path": file, "focus": false }),
    );
    edit_buffer(&mut h, "notes", "kept ");
    std::fs::write(&file, "second, longer\n").expect("written");
    let agent = client(&mut h, "agent");
    let pending = send(&mut h, &agent, "editor.wait", json!({ "path": file }));
    assert!(screen_shows(&mut h, "changed on disk"), "{}", h.screen());
    h.type_text("yes");
    assert_eq!(h.buffer("scratch"), "yes", "no key is taken");
    assert_eq!(h.buffer("notes"), "kept first\n", "and none drops the edits");
    answer(&mut h, "keep");
    api::call(&mut h, "wait_session", vec![Value::Int(5000)]).expect("a session");
    assert_eq!(h.buffer("notes"), "kept first\n");
    api::call(&mut h, "close", vec![agent]).expect("closed");
    drop(pending);
}

fn in_session(h: &Harness, name: &str) -> bool {
    h.core()
        .read(|r| {
            let ed = r.editor();
            ed.buffers
                .by_name(name)
                .is_some_and(|b| ned_core::edit_session::session_of(ed, b).is_some())
        })
        .unwrap_or(false)
}

#[test]
fn a_custom_event_passes_neither_for_a_loss_nor_for_another_buffers_event() {
    use ned_api_proto::client::WireEventKind;

    let (mut h, server) = started(&[]);
    let socket = text(&field(&server, "socket"));
    let scratch = h.update(|cx| {
        let scratch = cx.editor().buffers.by_name("scratch").expect("the buffer");
        let mut emit = |name: &str, buffer, payload| {
            let kind = ned_core::event::kinds::EventKind::custom(name).expect("a custom event");
            cx.emit(kind, buffer, vec![from_json(&payload)]);
        };
        let loss = json!({ "subscription": 1, "next_expected": 900, "oldest_available": 900 });
        emit("events.lost", None, loss);
        emit("test.after", Some(scratch), json!({ "buffer": 99, "by": "test" }));
        scratch.to_wire()
    });
    let heard = h.services_runtime().spawn(async move {
        let client = ned_api_proto::client::Client::connect(&Endpoint::named(&socket))
            .await
            .expect("connected");
        let names = vec!["events".to_owned(), "test".to_owned()];
        let mut events = client.subscribe(Some(0), names).await.expect("subscribed");
        let first = events.next().await.expect("the custom event");
        let second = events.next().await.expect("the stream goes on after it");
        (first, second)
    });
    h.wait_for(|_| heard.is_finished(), std::time::Duration::from_secs(5))
        .expect("both events arrive");
    let (first, second) = h.services_runtime().block_on(heard).expect("the subscriber");
    assert_eq!(
        (first.kind, first.name.as_str()),
        (WireEventKind::Event, "events.lost")
    );
    assert_eq!(second.name, "test.after");
    let params: serde_json::Value = second.params.decode().expect("an object");
    assert_eq!(params, json!({ "buffer": scratch, "by": "test" }));
}

#[test]
fn a_cancelled_queued_command_lets_no_later_one_overtake_the_running_one() {
    let (mut h, _) = started(&[]);
    register_commands(&mut h);
    let agent = client(&mut h, "agent");
    let slow = send(&mut h, &agent, "command.run", json!({ "name": "test.slow" }));
    let mid = send(&mut h, &agent, "command.run", json!({ "name": "test.fast" }));
    let last = send(&mut h, &agent, "command.run", json!({ "name": "test.last" }));
    assert!(screen_shows(&mut h, "slow started"), "{}", h.screen());
    cancel_command(&mut h, &agent, mid);
    assert!(
        waiting(&mut h, &last),
        "the last call still waits for the running one"
    );
    assert_eq!(h.buffer("scratch"), "", "nothing overtook the slow command");
    h.advance(std::time::Duration::from_secs(5));
    api::call(&mut h, "wait", vec![slow]).expect("the first ends");
    api::call(&mut h, "wait", vec![last]).expect("the last ends");
    assert_eq!(h.buffer("scratch"), "SL", "the cancelled call never ran");
}

#[test]
fn a_running_command_cancelled_keeps_its_turn_until_it_ends() {
    let (mut h, _) = started(&[]);
    register_commands(&mut h);
    let agent = client(&mut h, "agent");
    let slow = send(&mut h, &agent, "command.run", json!({ "name": "test.slow" }));
    let next = send(&mut h, &agent, "command.run", json!({ "name": "test.fast" }));
    assert!(screen_shows(&mut h, "slow started"), "{}", h.screen());
    cancel_command(&mut h, &agent, slow);
    assert!(
        waiting(&mut h, &next),
        "the core still runs the cancelled command"
    );
    h.advance(std::time::Duration::from_secs(5));
    api::call(&mut h, "wait", vec![next]).expect("the next ends");
    assert_eq!(h.buffer("scratch"), "SF");
}

fn slow(
    core: ned_core::AsyncCx,
    inv: ned_core::Invocation,
    _args: ned_core::command::Args,
) -> futures_util::future::LocalBoxFuture<'static, ned_core::CmdResult> {
    Box::pin(async move {
        let until = core.services().clock.now() + std::time::Duration::from_secs(5);
        core.update(|cx| cx.editor().message("slow started"))?;
        core.sleep_until(until).await;
        insert_at_end(&core, inv.buffer, "S")
    })
}

fn patient(
    core: ned_core::AsyncCx,
    inv: ned_core::Invocation,
    _args: ned_core::command::Args,
) -> futures_util::future::LocalBoxFuture<'static, ned_core::CmdResult> {
    Box::pin(async move {
        core.update(|cx| cx.editor().message("patient started"))?;
        inv.cancel.cancelled().await;
        core.update(|cx| cx.editor().message("patient cancelled"))?;
        Err(ned_core::CmdError::Cancelled)
    })
}

fn insert(cx: &mut ned_core::Cx<'_>, inv: &ned_core::Invocation, text: &str) -> ned_core::CmdResult {
    let end = cx.editor().buffers.get(inv.buffer).map_or(0, |b| b.text().len());
    cx.edit(inv.buffer)
        .and_then(|mut tx| tx.insert(end, text))
        .map_err(|err| ned_core::CmdError::user(err.to_string()))
}

fn fast(
    cx: &mut ned_core::Cx<'_>,
    inv: &ned_core::Invocation,
    _args: &ned_core::command::Args,
) -> ned_core::CmdResult {
    insert(cx, inv, "F")
}

fn last(
    cx: &mut ned_core::Cx<'_>,
    inv: &ned_core::Invocation,
    _args: &ned_core::command::Args,
) -> ned_core::CmdResult {
    insert(cx, inv, "L")
}

fn unsafe_command(
    cx: &mut ned_core::Cx<'_>,
    inv: &ned_core::Invocation,
    _args: &ned_core::command::Args,
) -> ned_core::CmdResult {
    insert(cx, inv, "U")
}

fn insert_at_end(core: &ned_core::AsyncCx, buffer: ned_base::BufferId, text: &str) -> ned_core::CmdResult {
    core.update(|cx| {
        let end = cx.editor().buffers.get(buffer).map_or(0, |b| b.text().len());
        cx.edit(buffer)
            .and_then(|mut tx| tx.insert(end, text))
            .map_err(|err| ned_core::CmdError::user(err.to_string()))
    })?
}

#[test]
fn askpass_reads_a_masked_secret_in_a_prompt() {
    let (mut h, _) = started(&[]);
    let job = client(&mut h, "job");
    let pending = api::call(
        &mut h,
        "send",
        vec![
            job,
            Value::Str(Arc::from("askpass.read")),
            spec(json!({ "prompt": "Password for 'https://host': " })),
        ],
    )
    .expect("sent");
    assert!(screen_shows(&mut h, "Password for"), "{}", h.screen());
    h.keys("h u n t e r DEL 2");
    assert_eq!(
        h.buffer("Minibuf-1"),
        "Password for 'https://host': ******",
        "the prompt shows a `*` per character, its secret in no buffer"
    );
    h.keys("RET");
    let answered = api::call(&mut h, "wait", vec![pending]).expect("answered");
    assert_eq!(text(&field(&field(&answered, "result"), "answer")), "hunte2");
    let shown = h.screen();
    assert!(!shown.contains("hunte"), "the secret is never shown: {shown}");
    let lossage = h.update(|cx| ned_core::command::lossage::recent(cx.editor()));
    let secret = |stroke: &ned_core::command::lossage::Stroke| match &stroke.typed {
        ned_core::command::lossage::Typed::Key(key) => {
            ned_core::prompt::keys::char_of(*key).is_some_and(|c| "hunter2".contains(c))
        }
        ned_core::command::lossage::Typed::Text(_) => true,
    };
    assert!(
        !lossage.iter().any(secret),
        "the secret's keys stay out of lossage: {lossage:?}"
    );
    h.keys("q");
    let lossage = h.update(|cx| ned_core::command::lossage::recent(cx.editor()));
    assert!(!lossage.is_empty(), "later keys are recorded again");
}

#[test]
fn a_masked_read_refused_with_c_g_or_left_by_its_caller_closes_its_prompt() {
    let (mut h, _) = started(&[]);
    let job = client(&mut h, "job");
    let ask = |h: &mut Harness, who: &Value| {
        api::call(
            h,
            "send",
            vec![
                who.clone(),
                Value::Str(Arc::from("askpass.read")),
                spec(json!({ "prompt": "Passphrase for key: " })),
            ],
        )
        .expect("sent")
    };
    let pending = ask(&mut h, &job);
    assert!(screen_shows(&mut h, "Passphrase for key"), "{}", h.screen());
    h.keys("x C-g");
    let refused = api::call(&mut h, "wait", vec![pending]).expect("answered");
    assert_eq!(text(&field(&field(&refused, "error"), "kind")), "user_rejected");
    assert!(!h.screen().contains("Passphrase for key"), "{}", h.screen());
    let leaving = client(&mut h, "job");
    let pending = ask(&mut h, &leaving);
    assert!(screen_shows(&mut h, "Passphrase for key"), "{}", h.screen());
    api::call(&mut h, "close", vec![leaving]).expect("closed");
    h.wait_for(
        |h| !h.screen().contains("Passphrase for key"),
        std::time::Duration::from_secs(5),
    )
    .expect("the prompt closes with its caller's connection");
    drop(pending);
}

#[test]
fn a_refused_asker_asks_no_more_but_another_asks_again() {
    let (mut h, _) = started(&[]);
    let job = client(&mut h, "job");
    // SSH can retry with a new helper. `asker` is the PID of SSH itself.
    let ask = |h: &mut Harness, asker: u32| {
        let params = json!({ "prompt": "u@fake's password: ", "asker": asker });
        send(h, &job, "askpass.read", params)
    };
    let pending = ask(&mut h, 4242);
    assert!(screen_shows(&mut h, "fake's password"), "{}", h.screen());
    h.keys("C-g");
    let refused = api::call(&mut h, "wait", vec![pending]).expect("answered");
    assert_eq!(text(&field(&field(&refused, "error"), "kind")), "user_rejected");
    let again = ask(&mut h, 4242);
    let refused = api::call(&mut h, "wait", vec![again]).expect("answered at once");
    assert_eq!(text(&field(&field(&refused, "error"), "kind")), "user_rejected");
    assert!(
        !h.screen().contains("fake's password"),
        "no second prompt: {}",
        h.screen()
    );
    let other = ask(&mut h, 4243);
    assert!(
        screen_shows(&mut h, "fake's password"),
        "another asker is asked: {}",
        h.screen()
    );
    h.type_text("hunter2");
    h.keys("RET");
    let answered = api::call(&mut h, "wait", vec![other]).expect("answered");
    assert_eq!(text(&field(&field(&answered, "result"), "answer")), "hunter2");
}

#[test]
fn streamed_locations_keep_the_first_rows_and_belong_to_one_caller() {
    let (mut h, _) = started_in(&[("a.txt", "one\ntwo\n")], 48);
    let producer = client(&mut h, "agent");
    let other = client(&mut h, "agent");
    let begin = json!({
        "title": "review", "more": true, "items": [{"path": "a.txt", "line": 0}]
    });
    let first = ok(&mut h, &producer, "locations.show", begin.clone());
    let Value::Int(wire) = field(&first, "buffer") else {
        panic!("missing buffer")
    };
    assert_eq!(h.buffer("Locations: review"), "a.txt:1: \n");
    let finish = json!({"title":"review", "buffer":wire, "items":[{"path":"a.txt","line":1}]});
    let refused = attempt(&mut h, &other, "locations.show", finish.clone());
    assert!(!matches!(field(&refused, "error"), Value::Nil));
    let last = ok(&mut h, &producer, "locations.show", finish.clone());
    assert_eq!(field(&last, "buffer"), Value::Int(wire));
    assert_eq!(h.buffer("Locations: review"), "a.txt:1: \na.txt:2: \n");
    h.settle();
    assert_eq!(h.echo(), None);
    let closed = attempt(&mut h, &producer, "locations.show", finish.clone());
    assert!(!matches!(field(&closed, "error"), Value::Nil));

    let again = ok(&mut h, &producer, "locations.show", begin);
    assert_eq!(field(&again, "buffer"), Value::Int(wire));
    let mut failed = finish;
    failed["error"] = json!("input stopped");
    ok(&mut h, &producer, "locations.show", failed);
    h.settle();
    assert!(
        h.echo()
            .is_some_and(|text| text.starts_with("review: 2 locations, input stopped in "))
    );
}

#[test]
fn a_hand_off_answers_before_the_file_is_read_and_goes_to_its_position_once_it_is() {
    let row = "a line!\n";
    let first_rows = ned_core::files::visit::FIRST_PART as usize / row.len();
    let lines = row.repeat(first_rows) + "last\n";
    let (mut h, gate) = Gate::with_text(&lines);
    gate.block(Step::Read);
    let user = client(&mut h, "user");
    let path = h.path("notes.txt").display().to_string();
    let opened = ok(
        &mut h,
        &user,
        "file.open",
        json!({ "path": path, "line": 1500, "col": 2, "wait": false }),
    );
    let buffer = field(&opened, "buffer").as_int().expect("opened buffer");
    gate.wait(&mut h);
    assert!(h.buffer("notes.txt").is_empty());
    let pending = send(&mut h, &user, "buffer.read", json!({ "path": path }));
    gate.block(Step::Read);
    gate.release.notify_one();
    gate.wait(&mut h);
    assert_eq!(h.buffer("notes.txt").len(), first_rows * row.len());
    assert!(waiting(&mut h, &pending), "the read needs the whole file");
    let tail = send(
        &mut h,
        &user,
        "buffer.read",
        json!({ "buffer": buffer, "start_line": first_rows }),
    );
    assert!(waiting(&mut h, &tail), "the last line has not arrived");
    gate.release.notify_one();
    let answer = api::call(&mut h, "wait", vec![pending]).expect("read answered");
    let read = field(&answer, "result");
    assert_eq!(field(&read, "buffer"), Value::Int(buffer));
    assert_eq!(text(&field(&read, "text")), lines);
    assert_eq!(field(&read, "line_count"), Value::Int(first_rows as i64 + 1));
    let answer = api::call(&mut h, "wait", vec![tail]).expect("last line");
    let last = field(&answer, "result");
    assert_eq!(text(&field(&last, "text")), "last\n");
    assert_eq!(field(&last, "line_count"), field(&read, "line_count"));
    assert_eq!(field(&last, "revision"), field(&read, "revision"));
    let at = h.update(|cx| {
        let ed = cx.editor();
        let b = ed.buffers.by_name("notes.txt").expect("the buffer");
        ed.flush(b);
        let view = ed.view_showing(b).expect("shown");
        let v = ed.views.get(view).expect("the view");
        let head = v.sels.primary().head;
        ed.buffers
            .get(b)
            .expect("the buffer")
            .text()
            .to_line_col(head, ned_base::ColumnUnit::Utf16)
    });
    assert_eq!(at, (1500, 2), "0-based line and UTF-16 column");
}

fn streamed_text() -> String {
    let row = "a line!\n";
    row.repeat(ned_core::files::visit::FIRST_PART as usize / row.len()) + "tail\n"
}

/// Hold the second read after the first part has reached the buffer.
fn open_prefix(h: &mut Harness, gate: &Gate, user: &Value, name: &str) -> PathBuf {
    let path = h.path(name);
    gate.block(Step::Read);
    ok(h, user, "file.open", json!({ "path": path, "wait": false }));
    gate.wait(h);
    gate.block(Step::Read);
    gate.release.notify_one();
    gate.wait(h);
    assert_eq!(h.buffer(name).len(), ned_core::files::visit::FIRST_PART as usize);
    path
}

fn propose_during_load(h: &mut Harness, gate: &Gate, user: &Value, name: &str, text: &str) -> Value {
    let path = open_prefix(h, gate, user, name);
    // Let the proposal stat the file while the earlier read still waits.
    gate.block(Step::Stat);
    let pending = send(h, user, "review.propose", json!({ "path": path, "text": text }));
    gate.wait(h);
    gate.release.notify_last();
    assert!(waiting(h, &pending));
    assert!(!visited(h, &format!("proposal: {name}")));
    pending
}

#[test]
fn an_unchanged_proposal_waits_for_the_tail_of_a_streamed_visit() {
    let lines = streamed_text();
    let (mut h, gate) = Gate::with_text(&lines);
    let user = client(&mut h, "user");
    let pending = propose_during_load(&mut h, &gate, &user, "notes.txt", &lines);
    gate.release.notify_one();
    let done = api::call(&mut h, "wait", vec![pending, Value::Int(5000)]).expect("no review needed");
    assert_eq!(text(&field(&field(&done, "result"), "outcome")), "accepted");
    assert_eq!(h.buffer("notes.txt"), lines);
    assert_eq!(h.fixture().read("notes.txt"), Some(lines));
}

#[test]
fn a_reviewed_edit_checks_the_revision_after_a_restart_of_the_same_length() {
    let (mut h, gate) = Gate::with_text(&streamed_text());
    let user = client(&mut h, "user");
    let agent = client(&mut h, "agent");
    let path = open_prefix(&mut h, &gate, &user, "notes.txt");
    let revision = h.update(|cx| {
        let ed = cx.editor();
        let id = ed.buffers.visiting(&path).expect("visiting");
        ed.flush(id);
        ed.buffers.get(id).expect("buffer").version().0
    });
    let edit = json!({
        "path": path, "base_revision": revision,
        "edits": [{ "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } },
                    "text": "A" }]
    });
    let pending = send(&mut h, &agent, "buffer.edit", edit);
    h.wait_for(
        |h| {
            h.core()
                .live_tasks()
                .iter()
                .any(|(name, _)| name.as_ref() == "call:api")
        },
        std::time::Duration::from_secs(5),
    )
    .expect("the edit joined the load");
    let replacement = h.buffer("notes.txt").replacen('a', "A", 1);
    std::fs::write(path, &replacement).expect("replace the prefix and drop the tail");
    gate.release.notify_one();
    assert_eq!(ended(&mut h, pending), "conflict");
    assert_eq!(h.buffer("notes.txt"), replacement);
}

#[test]
fn a_proposal_does_not_follow_a_link_that_changes_during_a_visit() {
    use ned_platform::test_tools::symlink_or_skip;
    let (mut h, gate) = Gate::with_text(&streamed_text());
    let link = h.path("copy.txt");
    if !symlink_or_skip(h.path("notes.txt"), &link) {
        return;
    }
    let user = client(&mut h, "user");
    let pending = propose_during_load(&mut h, &gate, &user, "copy.txt", "another file\n");
    h.fixture()
        .write("other.txt", "another file\n")
        .expect("new target");
    std::fs::remove_file(&link).expect("unlink");
    assert!(symlink_or_skip(h.path("other.txt"), &link));
    gate.release.notify_one();
    assert_eq!(ended(&mut h, pending), "user");
    assert_eq!(h.buffer("copy.txt"), "another file\n");
    assert!(!visited(&mut h, "proposal: copy.txt"));
}

#[test]
fn only_the_visit_reports_a_failed_read_shared_with_a_proposal() {
    let (mut h, gate) = Gate::with_text(&streamed_text());
    let user = client(&mut h, "user");
    let pending = propose_during_load(&mut h, &gate, &user, "notes.txt", "new\n");
    std::fs::remove_file(h.path("notes.txt")).expect("remove the file before the last read");
    gate.release.notify_one();
    assert_eq!(ended(&mut h, pending), "not_found");
    h.update(|cx| {
        let errors: Vec<_> = cx
            .editor()
            .messages
            .lines()
            .filter(|line| line.contains("Cannot read"))
            .collect();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].starts_with("file.open:"), "{errors:?}");
    });
}

#[test]
fn stopping_the_server_removes_its_socket() {
    let (mut h, server) = started(&[]);
    let socket = text(&field(&server, "socket"));
    let running = h.update(|cx| ned_api::server::server(cx.editor()).expect("running"));
    running.stop();
    h.wait_for(
        |_| !Path::new(&socket).exists(),
        std::time::Duration::from_secs(5),
    )
    .expect("the socket is removed");
    h.wait_for(
        |_| matches!(running.status(), ned_api::server::Status::Down(_)),
        std::time::Duration::from_secs(5),
    )
    .unwrap();
    assert!(running.endpoint().is_none());
}

#[test]
fn a_cancelled_command_run_cancels_its_invocation() {
    let (mut h, _) = started(&[]);
    register_commands(&mut h);
    let user = client(&mut h, "user");
    let pending = send(&mut h, &user, "command.run", json!({ "name": "test.patient" }));
    assert!(
        h.wait_for(
            |h| h.buffer("Messages").contains("patient started"),
            std::time::Duration::from_secs(5)
        )
        .is_ok(),
        "the command runs"
    );
    api::call(&mut h, "cancel", vec![pending]).expect("cancelled");
    assert!(
        h.wait_for(
            |h| h.buffer("Messages").contains("patient cancelled"),
            std::time::Duration::from_secs(5)
        )
        .is_ok(),
        "the invocation saw its token fall: {}",
        h.buffer("Messages")
    );
}

#[test]
fn buffer_revert_reads_the_file_again() {
    let (mut h, _) = started(&[("r.txt", "old\n")]);
    let user = client(&mut h, "user");
    let file = h.path("r.txt");
    let path = file.display().to_string();
    ok(&mut h, &user, "file.open", json!({ "path": path }));
    h.settle();
    std::fs::write(&file, "new\n").expect("written");
    let done = ok(&mut h, &user, "buffer.revert", json!({ "path": path }));
    assert_eq!(field(&done, "reverted"), Value::Bool(true));
    assert_eq!(h.buffer("r.txt"), "new\n");
    edit_buffer(&mut h, "r.txt", "mine ");
    std::fs::write(&file, "newer\n").expect("written");
    let pending = send(&mut h, &user, "buffer.revert", json!({ "path": path }));
    assert!(
        screen_shows(&mut h, "Discard edits and reread from"),
        "a modified buffer asks first"
    );
    h.keys("n");
    let kept = api::call(&mut h, "wait", vec![pending]).expect("answered");
    assert_eq!(
        field(&field(&kept, "result"), "reverted"),
        Value::Bool(false),
        "{kept:?}"
    );
    assert_eq!(h.buffer("r.txt"), "mine new\n", "a no keeps the edits");
}

struct NoPty {
    starter: Rc<dyn ned_core::term::TermStarter>,
    attempts: Rc<std::cell::Cell<usize>>,
}

impl NoPty {
    fn install(h: &mut Harness) -> Rc<Self> {
        h.update(|cx| {
            let hook = &mut cx.editor().reg.hooks.term_starter;
            let starter = Rc::new(Self {
                starter: hook.take().expect("the terminal feature is installed"),
                attempts: Rc::default(),
            });
            *hook = Some(starter.clone());
            starter
        })
    }
}

impl ned_core::term::TermStarter for NoPty {
    fn prepare(
        &self,
        cx: &mut ned_core::Cx<'_>,
        argv: &[String],
        dir: &Path,
        view: ned_base::ViewId,
        name: Option<&str>,
    ) -> ned_core::term::PreparedTerminal {
        let buffer = self.starter.prepare(cx, argv, dir, view, name).buffer;
        let attempts = Rc::clone(&self.attempts);
        ned_core::term::PreparedTerminal {
            buffer,
            launch: Box::new(move |cx| {
                attempts.set(attempts.get() + 1);
                cx.editor().kill_buffer(buffer);
                Err(ned_core::CmdError::user("Cannot create a terminal: no PTY"))
            }),
        }
    }
}

#[test]
fn a_frame_whose_terminal_cannot_start_goes_again() {
    let (mut h, _) = started(&[]);
    let starter = NoPty::install(&mut h);
    let me = client(&mut h, "user");
    let frames = h.update(|cx| cx.editor().frames.len());
    let params = json!({ "options": { "frame.class": "com.local.quake" }, "terminal": [] });
    let outcome = attempt(&mut h, &me, "frame.new", params);
    assert!(!matches!(field(&outcome, "error"), Value::Nil), "{outcome:?}");
    assert_eq!(starter.attempts.get(), 1);
    assert_eq!(
        h.update(|cx| cx.editor().frames.len()),
        frames,
        "the frame opened for it is gone"
    );
}

/// Leave native window requests pending so the test can answer them.
fn use_window_sink(h: &mut Harness) -> FrameId {
    h.update(|cx| {
        let ed = cx.editor();
        ed.ext.insert(WindowSink(Arc::new(|_| {})));
        ed.focused_frame().expect("the initial frame")
    })
}

fn pending_window(h: &mut Harness, first: FrameId) -> (FrameId, u64) {
    h.wait_for(
        |h| {
            h.core()
                .read(|r| r.editor().frames.len() == 2)
                .expect("the core is free")
        },
        std::time::Duration::from_secs(5),
    )
    .expect("the new frame is waiting for its window");
    h.update(|cx| {
        let ed = cx.editor();
        let other = ed.frames.keys().find(|id| *id != first).expect("the new frame");
        assert!(ed.frames[first].focused && !ed.frames[other].focused);
        (other, ed.frames[other].attachment)
    })
}

#[test]
fn a_client_terminal_starts_only_when_its_window_is_ready() {
    use ned_display::UiMsg;

    let (mut h, _) = started(&[]);
    let user = client(&mut h, "user");
    let starter = NoPty::install(&mut h);
    let first = use_window_sink(&mut h);
    for ready in [false, true] {
        let pending = send(&mut h, &user, "frame.new", json!({ "terminal": ["command"] }));
        let (frame, attachment) = pending_window(&mut h, first);
        assert_eq!(starter.attempts.get(), 0);
        if ready {
            h.send(UiMsg::UiReady { frame, attachment });
            assert_eq!(ended(&mut h, pending), "user");
        } else {
            h.send(UiMsg::FrameFailed {
                frame,
                attachment,
                reason: "no fonts".into(),
            });
            assert_eq!(ended(&mut h, pending), "io");
        }
        assert_eq!(starter.attempts.get(), usize::from(ready));
        assert_eq!(h.update(|cx| cx.editor().frames.len()), 1);
    }
}

#[test]
fn a_pipe_waits_for_its_window_without_taking_a_pending_terminal() {
    use ned_core::server;
    use ned_display::UiMsg;

    let (mut h, _) = started(&[]);
    let (term, pipe) = (client(&mut h, "user"), client(&mut h, "user"));
    let starter = NoPty::install(&mut h);
    let main = use_window_sink(&mut h);
    h.update(server::start_windowless);
    let launch = send(&mut h, &term, "frame.new", json!({ "terminal": [] }));
    let limit = std::time::Duration::from_secs(5);
    h.wait_for(
        |h| h.snapshot().frames.len() == 1 && h.snapshot().frames[0].id != main,
        limit,
    )
    .unwrap();
    let terminal = h.snapshot().frames[0].id;
    let input = send(&mut h, &pipe, "buffer.create", json!({ "text": "piped" }));
    h.wait_for(|h| h.snapshot().frames.len() == 2, limit).unwrap();
    let (shell, editor) = h.update(|cx| {
        let ed = cx.editor();
        assert!(ed.buffers.by_name("stdin").is_none());
        (ed.frames[terminal].attachment, ed.frames[main].attachment)
    });
    h.send(UiMsg::UiReady {
        frame: terminal,
        attachment: shell,
    });
    assert_eq!(ended(&mut h, launch), "user");
    assert_eq!(starter.attempts.get(), 1);
    assert!(waiting(&mut h, &input));
    h.send(UiMsg::UiReady {
        frame: main,
        attachment: editor,
    });
    let done = api::call(&mut h, "wait", vec![input]).expect("pipe reply");
    assert_eq!(text(&field(&field(&done, "result"), "name")), "stdin");
    assert_eq!(h.buffer("stdin"), "piped");
}

#[test]
fn a_terminal_window_owns_its_buffer_and_launch_until_ready() {
    let (mut h, _) = started(&[]);
    let me = client(&mut h, "user");
    // A display that came back before the restart needs no new window yet.
    ok(&mut h, &me, "$/restart_display", json!({"DISPLAY": ":2"}));
    assert_eq!(h.snapshot().frames.len(), 1);
    let starter = NoPty::install(&mut h);
    let first = use_window_sink(&mut h);
    let limit = std::time::Duration::from_secs(5);
    for outcome in ["failed", "cancelled", "ready"] {
        let pending = send(&mut h, &me, "frame.new", json!({ "terminal": ["probe"] }));
        h.wait_for(|h| h.snapshot().frames.len() == 2, limit).unwrap();
        let window = h.snapshot().frames.iter().find(|f| f.id != first).unwrap();
        assert!(window.window.pending_content);
        let frame = window.id;
        let attachment = window.window.attachment;
        let buffer = h.update(|cx| {
            let ed = cx.editor();
            let buffer = ed.views[ed.focused_view(frame).unwrap()].buffer;
            assert!(matches!(
                ed.buffers.get(buffer).unwrap().kind,
                ned_core::BufferKind::Terminal(_)
            ));
            buffer
        });
        assert_eq!(starter.attempts.get(), 0);
        match outcome {
            "failed" => {
                h.send(ned_display::UiMsg::FrameFailed {
                    frame,
                    attachment,
                    reason: "no surface".into(),
                });
                assert_eq!(ended(&mut h, pending), "io");
            }
            "cancelled" => {
                cancel_command(&mut h, &me, pending);
                h.wait_for(|h| h.snapshot().frames.len() == 1, limit).unwrap();
                h.send(ned_display::UiMsg::UiReady { frame, attachment });
            }
            _ => {
                h.send(ned_display::UiMsg::UiReady { frame, attachment });
                assert_eq!(ended(&mut h, pending), "user");
            }
        }
        assert_eq!(starter.attempts.get(), usize::from(outcome == "ready"));
        h.update(|cx| {
            let ed = cx.editor();
            assert!(!ed.frames.contains_key(frame));
            assert!(ed.buffers.get(buffer).is_none());
        });
    }
}

#[test]
fn a_cancelled_open_leaves_the_file_to_the_client_that_opened_it_too() {
    let (mut h, gate) = Gate::with_text("text\n");
    gate.block(Step::Read);
    let (first, second) = (client(&mut h, "user"), client(&mut h, "user"));
    let path = h.path("notes.txt").display().to_string();
    let open = |h: &Harness| {
        h.core()
            .read(|r| r.editor().buffers.by_name("notes.txt").is_some())
            .unwrap()
    };
    let waiting_open = send(&mut h, &first, "file.open", json!({ "path": path }));
    gate.wait(&mut h);
    ok(
        &mut h,
        &second,
        "file.open",
        json!({ "path": path, "wait": false }),
    );
    cancel_command(&mut h, &first, waiting_open);
    h.settle();
    gate.release.notify_one();
    h.wait_for(|h| h.screen().contains("text"), std::time::Duration::from_secs(5))
        .expect("the second client's file is read");
    assert_eq!(h.buffer("notes.txt"), "text\n");

    h.update(|cx| {
        let b = cx.editor().buffers.by_name("notes.txt").unwrap();
        cx.editor().kill_buffer(b);
    });
    gate.block(Step::Read);
    let alone = send(&mut h, &first, "file.open", json!({ "path": path }));
    gate.wait(&mut h);
    cancel_command(&mut h, &first, alone);
    h.wait_for(|h| !open(h), std::time::Duration::from_secs(5))
        .expect("the cancelled open takes its buffer away");
}

#[derive(Clone, Copy, PartialEq)]
enum Step {
    Read,
    Denied,
    Stat,
    Write,
}

#[derive(Default)]
struct Gate {
    step: parking_lot::Mutex<Option<Step>>,
    release: tokio::sync::Notify,
}

impl Gate {
    fn editor() -> (Harness, Arc<Self>) {
        Self::with_text("one\n")
    }

    fn with_text(text: &str) -> (Harness, Arc<Self>) {
        let mut services = api::services();
        let gate = Arc::new(Self::default());
        let held = gate.clone();
        services.vfs = Some(Arc::new(move |vfs| Arc::new(Held(vfs, held.clone()))));
        let mut h = Harness::new(HarnessOpts {
            services,
            files: vec![("notes.txt".into(), text.into())],
            ..Default::default()
        })
        .expect("editor");
        api::call(&mut h, "start", Vec::new()).expect("the server starts");
        (h, gate)
    }

    fn block(&self, step: Step) {
        *self.step.lock() = Some(step);
    }

    fn wait(&self, h: &mut Harness) {
        h.wait_for(|_| self.step.lock().is_none(), std::time::Duration::from_secs(5))
            .expect("the operation started");
    }

    fn hold<'a, T: 'a>(&'a self, step: Step, p: &Path, then: BoxFuture<'a, T>) -> BoxFuture<'a, T> {
        if !(p.ends_with("notes.txt") || p.ends_with("copy.txt"))
            || self.step.lock().take_if(|s| *s == step).is_none()
        {
            return then;
        }
        Box::pin(async move {
            self.release.notified().await;
            then.await
        })
    }
}

struct Held(Arc<dyn Vfs>, Arc<Gate>);

impl Vfs for Held {
    fn stat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
        self.1.hold(Step::Stat, p, self.0.stat(p))
    }
    fn read(&self, p: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
        self.0.read(p)
    }
    fn read_at(&self, p: &Path, offset: u64, len: u64) -> BoxFuture<'_, io::Result<Bytes>> {
        self.1.hold(Step::Read, p, self.0.read_at(p, offset, len))
    }
    fn read_max(&self, p: &Path, limit: u64) -> BoxFuture<'_, io::Result<Bytes>> {
        let read = self.0.read_max(p, limit);
        // Only hold the full content read. Discovery and size checks must still work.
        if limit == ned_core::files::visit::MAX_TEXT_BYTES - 1 {
            if p.ends_with("notes.txt") && self.1.step.lock().take_if(|s| *s == Step::Denied).is_some() {
                return Box::pin(async { Err(io::ErrorKind::PermissionDenied.into()) });
            }
            self.1.hold(Step::Read, p, read)
        } else {
            read
        }
    }
    fn canonicalize(&self, p: &Path) -> BoxFuture<'_, io::Result<PathBuf>> {
        self.0.canonicalize(p)
    }
    fn list_dir(&self, p: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
        self.0.list_dir(p)
    }
    fn save(&self, p: &Path, data: Bytes, request: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
        self.1.hold(Step::Write, p, self.0.save(p, data, request))
    }
}

#[test]
fn the_root_edit_prompt_names_the_refused_file_after_every_visit() {
    use ned_core::buffer::BufferSpec;
    use ned_core::view::{DisplayAction, DisplayParams, Side, display_buffer, side};

    for command in ["file.find_other_window", "file.find_read_only", "file.find"] {
        let (mut h, gate) = Gate::editor();
        if command == "file.find" {
            h.update(|cx| {
                let panel = cx.editor().create_buffer(BufferSpec::log("Panel"));
                cx.editor()
                    .buffers
                    .get_mut(panel)
                    .unwrap()
                    .ext
                    .insert(side::KeepsWindow);
                let action = DisplayAction::Side {
                    side: Side::Left,
                    slot: 0,
                    size: None,
                };
                let params = DisplayParams {
                    select: true,
                    ..DisplayParams::PLAIN
                };
                let view = display_buffer(cx, panel, action, params).unwrap();
                assert!(side::kept(cx.editor(), view).is_some());
            });
        }
        gate.block(Step::Denied);
        h.keys(&format!("M-x {command} RET notes.txt RET")).settle();
        assert!(
            h.buffer("Messages").contains("opens it as "),
            "{command}: {}",
            h.screen()
        );
        h.keys("M-x file.sudo_edit RET").settle();
        assert!(
            h.buffer("Minibuf-1").contains("notes.txt"),
            "{command}: {}",
            h.screen()
        );
        h.keys("C-g").settle();
    }
}

#[test]
fn a_save_reports_the_revision_it_wrote_not_a_later_edit() {
    for step in [Step::Write, Step::Stat] {
        let (mut h, gate) = Gate::editor();
        let (saver, editor) = (client(&mut h, "user"), client(&mut h, "user"));
        let path = h.path("notes.txt").display().to_string();
        ok(&mut h, &saver, "file.open", json!({ "path": path }));
        let insert = |h: &mut Harness, text: &str| {
            let at = json!({ "line": 0, "character": 0 });
            let edit =
                json!({ "path": path, "edits": [{ "range": { "start": at, "end": at }, "text": text }] });
            ok(h, &editor, "buffer.edit", edit)
        };
        if step == Step::Write {
            insert(&mut h, "a");
        }
        let saved = revision(&mut h, &saver, &path);
        let disk = h.buffer("notes.txt");
        gate.block(step);
        let saving = send(&mut h, &saver, "buffer.save", json!({ "path": path }));
        gate.wait(&mut h);
        let later = field(&insert(&mut h, "b"), "revision");
        assert_ne!(Value::Int(saved), later);
        gate.release.notify_one();
        let done = api::call(&mut h, "wait", vec![saving, Value::Int(5000)]).unwrap();
        let result = field(&done, "result");
        assert_eq!(field(&result, "revision"), Value::Int(saved), "{done:?}");
        assert_eq!(
            text(&field(&result, "path")),
            ned_platform::path::shown(&h.path("notes.txt")).into_owned()
        );
        assert_eq!(std::fs::read_to_string(h.path("notes.txt")).unwrap(), disk);
        assert_eq!(h.buffer("notes.txt"), format!("b{disk}"));
        h.update(|cx| {
            let ed = cx.editor();
            let buffer = ed.buffers.by_name("notes.txt").unwrap();
            assert!(ed.buffers.get(buffer).unwrap().modified());
        });
    }
}

#[test]
fn finishing_behind_save_as_never_writes_the_next_edit_to_the_copy() {
    use ned_core::files::save;
    use ned_core::prompt::Asker;

    let (mut h, gate) = Gate::editor();
    let user = client(&mut h, "user");
    let path = h.path("notes.txt");
    let pending = send(&mut h, &user, "editor.wait", json!({ "path": path }));
    api::call(&mut h, "wait_session", vec![Value::Int(5000)]).expect("the session starts");
    let b = h.update(|cx| cx.editor().buffers.by_name("notes.txt").unwrap());
    let copy = h.path("copy.txt");
    let to = copy.clone();
    gate.block(Step::Write);
    let saved = h.run("save as", move |core| async move {
        let cancel = ned_base::CancelToken::never();
        let asker = core
            .read(|r| Asker::focused(r.editor(), cancel.clone()))
            .unwrap()
            .unwrap();
        let destination = save::write_path(&core, b, asker, to).unwrap();
        save::save_as(&core, b, destination, &cancel).await.unwrap();
    });
    assert!(saved.is_none(), "Save As still holds the save turn");
    gate.wait(&mut h);
    edit_buffer(&mut h, "notes.txt", "later ");
    h.keys("C-c C-c").settle();
    assert!(waiting(&mut h, &pending));
    gate.release.notify_one();
    h.settle();
    assert!(waiting(&mut h, &pending));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\n");
    assert_eq!(std::fs::read_to_string(&copy).unwrap(), "one\n");
    assert_eq!(h.buffer("copy.txt"), "later one\n");
    h.update(|cx| {
        assert!(cx.editor().buffers.get(b).unwrap().modified());
        assert!(ned_core::edit_session::session_of(cx.editor(), b).is_some());
    });
    cancel_command(&mut h, &user, pending);
}

#[test]
fn the_last_waiter_stops_a_shared_read_in_either_order() {
    let limit = std::time::Duration::from_secs(5);
    for creator_first in [true, false] {
        let (mut h, gate) = Gate::editor();
        let (first, second) = (client(&mut h, "user"), client(&mut h, "user"));
        let path = h.path("notes.txt");
        let frame = h.update(|cx| cx.editor().focused_frame().unwrap().to_wire());
        let opened = ok(&mut h, &second, "frame.new", json!({}));
        let Value::Int(other) = field(&opened, "frame") else {
            panic!("the second frame");
        };
        gate.block(Step::Read);
        let a = send(
            &mut h,
            &first,
            "file.open",
            json!({ "path": path, "frame": frame }),
        );
        gate.wait(&mut h);
        // Showing the file in a second window proves the second caller joined the read.
        let b = send(
            &mut h,
            &second,
            "file.open",
            json!({ "path": path, "frame": other }),
        );
        let views = |h: &Harness| {
            h.core()
                .read(|r| {
                    let ed = r.editor();
                    let buffer = ed.buffers.visiting(&path);
                    ed.views.iter().filter(|(_, v)| Some(v.buffer) == buffer).count()
                })
                .unwrap()
        };
        h.wait_for(|h| views(h) == 2, limit).expect("both clients joined");
        let (one, two) = if creator_first {
            ((first, a), (second, b))
        } else {
            ((second, b), (first, a))
        };
        cancel_command(&mut h, &one.0, one.1);
        h.settle();
        assert!(waiting(&mut h, &two.1));
        assert_eq!(views(&h), 2);
        cancel_command(&mut h, &two.0, two.1);
        h.wait_for(
            |h| {
                h.core()
                    .read(|r| r.editor().buffers.visiting(&path).is_none())
                    .unwrap()
            },
            limit,
        )
        .expect("the unneeded read ends without a permit");
        ok(&mut h, &two.0, "file.open", json!({ "path": path }));
        assert_eq!(h.buffer("notes.txt"), "one\n");
    }
}

fn selected_buffer_name(ed: &ned_core::Editor) -> Option<String> {
    let window = ned_core::list::target::selected_window(ed)?;
    let view = ed.views.get(window)?;
    Some(ed.buffers.get(view.buffer)?.name().to_string())
}

#[test]
fn early_clients_use_the_restarted_layout_with_automatic_restore_off() {
    use ned_core::session::restore;

    for pipe in [false, true] {
        let mut h = Harness::new(HarnessOpts {
            services: api::services(),
            files: vec![("notes.txt".into(), "first".into())],
            ..Default::default()
        })
        .expect("editor");
        h.update(|cx| {
            restore::starts_in_focused_frame(cx.editor());
            restore::reopen_frames(cx.editor());
        });
        api::call(&mut h, "start", Vec::new()).expect("the successor listens");
        let user = client(&mut h, "user");
        let before = h.update(|cx| selected_buffer_name(cx.editor()));
        let pending = if pipe {
            send(&mut h, &user, "buffer.create", json!({ "text": "input" }))
        } else {
            let path = h.path("notes.txt");
            send(&mut h, &user, "editor.wait", json!({ "path": path }))
        };
        ok(&mut h, &user, "ping", json!({}));
        h.settle();
        assert!(waiting(&mut h, &pending));
        h.update(|cx| {
            let ed = cx.editor();
            assert_eq!(selected_buffer_name(ed), before);
            let view = ned_core::list::target::selected_window(ed).unwrap();
            let restored = ed.create_buffer(ned_core::buffer::BufferSpec::scratch("restored"));
            ed.show_buffer(view, restored);
            restore::startup_over(ed);
        });
        if pipe {
            api::call(&mut h, "wait", vec![pending]).expect("pipe answered");
            assert_eq!(h.buffer("stdin"), "input");
        } else {
            api::call(&mut h, "wait_session", vec![Value::Int(5000)]).expect("the waiting file");
            h.keys("C-c C-k");
            api::call(&mut h, "wait", vec![pending]).expect("cancelled");
            assert_eq!(
                h.update(|cx| selected_buffer_name(cx.editor())).as_deref(),
                Some("restored")
            );
        }
    }
}

#[test]
fn an_older_wait_ends_while_the_newer_file_is_still_loading() {
    for finish in [true, false] {
        let (mut h, gate) = Gate::editor();
        let (first, second) = (client(&mut h, "user"), client(&mut h, "user"));
        let original = h.update(|cx| selected_buffer_name(cx.editor()));
        let a = h.path("a.txt");
        let b = h.path("notes.txt");
        let _older = send(&mut h, &first, "editor.wait", json!({ "path": a }));
        api::call(&mut h, "wait_session", vec![Value::Int(5000)]).expect("the first session");
        gate.block(Step::Read);
        let newer = send(&mut h, &second, "editor.wait", json!({ "path": b }));
        gate.wait(&mut h);
        assert!(!in_session(&h, "notes.txt"));
        api::call(&mut h, "close", vec![first]).expect("the first client leaves");
        h.wait_for(|h| !in_session(h, "a.txt"), std::time::Duration::from_secs(5))
            .expect("the first session ended");
        let shown = |h: &mut Harness| h.update(|cx| selected_buffer_name(cx.editor()));
        assert_eq!(shown(&mut h).as_deref(), Some("notes.txt"));
        if !finish {
            cancel_command(&mut h, &second, newer);
            h.settle();
            assert_eq!(shown(&mut h), original);
            assert!(!visited(&mut h, "notes.txt"));
            continue;
        }
        gate.release.notify_one();
        api::call(&mut h, "wait_session", vec![Value::Int(5000)]).expect("the second session");
        assert_eq!(shown(&mut h).as_deref(), Some("notes.txt"));
        h.keys("C-c C-c");
        let done = api::call(&mut h, "wait", vec![newer, Value::Int(5000)]).unwrap();
        assert_eq!(text(&field(&field(&done, "result"), "status")), "done");
        assert_eq!(shown(&mut h), original);
    }
}

#[test]
fn late_close_events_cannot_close_a_reopened_client_window() {
    use ned_core::server::{self, Frontend};
    use ned_display::{LifecycleEvent, UiMsg};

    let (mut h, _) = started(&[]);
    let frame = use_window_sink(&mut h);
    let (old, new, mut ready) = h.update(|cx| {
        let old = cx.editor().frames[frame].attachment;
        server::serve_as_daemon(cx);
        assert_eq!(server::open_frame(cx, Frontend::Gui, None).unwrap(), frame);
        let ready = server::wait_for_window(cx.editor(), frame).unwrap();
        (old, cx.editor().frames[frame].attachment, ready)
    });
    h.send(UiMsg::Lifecycle(LifecycleEvent::CloseRequested {
        frame,
        attachment: old,
    }));
    h.send(UiMsg::Lifecycle(LifecycleEvent::WindowLost {
        frame,
        attachment: old,
    }));
    h.send(UiMsg::UiReady {
        frame,
        attachment: new,
    });
    ready.try_recv().unwrap().expect("ready");
}

#[test]
fn a_client_window_gets_its_file_but_waits_for_focus_to_get_keys() {
    use ned_display::{InputEvent, UiMsg};

    let (mut h, _) = started(&[("a.txt", "a\n"), ("b.txt", "b\n")]);
    let user = client(&mut h, "user");
    let path = h.path("a.txt");
    ok(&mut h, &user, "file.open", json!({ "path": path }));
    let first = use_window_sink(&mut h);
    let pending = send(&mut h, &user, "frame.new", json!({}));
    let (frame, attachment) = pending_window(&mut h, first);
    h.send(UiMsg::UiReady { frame, attachment });
    let done = api::call(&mut h, "wait", vec![pending]).expect("the window opened");
    let Value::Int(id) = field(&field(&done, "result"), "frame") else {
        panic!("missing frame");
    };
    let path = h.path("b.txt");
    ok(&mut h, &user, "file.open", json!({ "path": path, "frame": id }));
    h.type_text("xé");
    assert_eq!(h.buffer("a.txt"), "xéa\n");
    assert_eq!(h.buffer("b.txt"), "b\n");
    h.queue(UiMsg::Input(InputEvent::Focus { frame, focused: true }))
        .keys("y")
        .queue(UiMsg::Input(InputEvent::Focus {
            frame: first,
            focused: false,
        }))
        .type_text("é");
    assert_eq!(h.buffer("b.txt"), "yéb\n");
}

fn outside(h: &Harness, name: &str, text: &str) -> PathBuf {
    let dir = h.isolation().root().join("elsewhere");
    std::fs::create_dir_all(&dir).expect("a directory");
    let path = dir.join(name);
    std::fs::write(&path, text).expect("written");
    path
}

fn ended(h: &mut Harness, pending: Value) -> String {
    let done = api::call(h, "wait", vec![pending]).expect("answered");
    text(&field(&field(&done, "error"), "kind"))
}

fn visited(h: &mut Harness, name: &str) -> bool {
    h.update(|cx| cx.editor().buffers.by_name(name).is_some())
}

#[test]
fn an_agents_file_outside_its_project_is_asked_about_before_it_opens() {
    let (mut h, _) = started(&[("in.txt", "in\n")]);
    let agent = client_with(&mut h, json!({ "class": "agent", "session": 7 }));
    let inside = h.path("in.txt");
    ok(&mut h, &agent, "file.open", json!({ "path": inside }));
    let path = outside(&h, "notes.txt", "another project's\n");
    for method in ["file.open", "editor.wait"] {
        let pending = send(&mut h, &agent, method, json!({ "path": path }));
        assert!(asked(&mut h, &format!("wants {method}")), "{}", h.screen());
        assert!(
            !visited(&mut h, "notes.txt"),
            "{method}: nothing opens before the answer"
        );
        answer(&mut h, "deny");
        assert_eq!(ended(&mut h, pending), "permission_denied");
        assert!(!visited(&mut h, "notes.txt"), "{method}");
    }
    // `always` applies to this directory only.
    let pending = send(&mut h, &agent, "file.open", json!({ "path": path }));
    assert!(asked(&mut h, "wants file.open"), "{}", h.screen());
    answer(&mut h, "always");
    assert_eq!(ended(&mut h, pending), "");
    assert!(visited(&mut h, "notes.txt"));
    let beside = outside(&h, "more.txt", "more\n");
    ok(&mut h, &agent, "file.open", json!({ "path": beside }));
    let upper = h.isolation().root().join("upper.txt");
    std::fs::write(&upper, "upper\n").expect("written");
    let pending = send(&mut h, &agent, "file.open", json!({ "path": upper }));
    assert!(asked(&mut h, "wants file.open"), "{}", h.screen());
    answer(&mut h, "deny");
    assert_eq!(ended(&mut h, pending), "permission_denied");
    let decisions = audited(&mut h);
    assert!(
        decisions
            .iter()
            .any(|d| d.starts_with("file.open ") && d.ends_with("elsewhere: allowed by the user")),
        "{decisions:?}"
    );
    let user = client(&mut h, "user");
    ok(&mut h, &user, "file.open", json!({ "path": upper }));
}

#[test]
fn a_link_in_the_project_does_not_take_an_agent_out_of_it_or_to_a_private_file() {
    let (mut h, _) = started(&[(".env", "private\n"), ("plain.txt", "plain\n")]);
    let agent = client(&mut h, "agent");
    let far = outside(&h, "far.txt", "another project's\n");
    let (link, settings, near) = (h.path("link.txt"), h.path("settings"), h.path("near.txt"));
    if !ned_platform::test_tools::symlink_or_skip(&far, &link) {
        return;
    }
    assert!(ned_platform::test_tools::symlink_or_skip(
        h.path(".env"),
        &settings
    ));
    assert!(ned_platform::test_tools::symlink_or_skip(
        h.path("plain.txt"),
        &near
    ));
    let pending = send(&mut h, &agent, "file.open", json!({ "path": link }));
    assert!(asked(&mut h, "wants file.open"), "{}", h.screen());
    assert!(
        screen_shows(&mut h, "elsewhere"),
        "where it leads: {}",
        h.screen()
    );
    answer(&mut h, "deny");
    assert_eq!(ended(&mut h, pending), "permission_denied");
    let other = outside(&h, "other.txt", "another file\n");
    let pending = send(&mut h, &agent, "file.open", json!({ "path": link }));
    assert!(asked(&mut h, "wants file.open"), "{}", h.screen());
    // Retarget the link while approval is pending. The original target must still open.
    std::fs::remove_file(&link).expect("removed");
    assert!(ned_platform::test_tools::symlink_or_skip(&other, &link));
    answer(&mut h, "allow");
    assert_eq!(ended(&mut h, pending), "");
    assert_eq!(h.buffer("far.txt"), "another project's\n");
    assert!(!visited(&mut h, "link.txt") && !visited(&mut h, "other.txt"));
    for path in [settings, h.path(".env")] {
        for method in ["file.open", "editor.wait"] {
            let outcome = attempt(&mut h, &agent, method, json!({ "path": path }));
            let error = field(&outcome, "error");
            assert_eq!(
                text(&field(&error, "kind")),
                "permission_denied",
                "{method} {path:?}"
            );
            assert!(
                text(&field(&error, "message")).contains("excluded from agents"),
                "{error:?}"
            );
        }
        assert!(
            !h.screen().contains("wants"),
            "refused without a question: {}",
            h.screen()
        );
    }
    ok(&mut h, &agent, "file.open", json!({ "path": near }));
}

#[test]
fn a_link_to_a_file_that_does_not_exist_yet_counts_as_that_file() {
    let (mut h, _) = started(&[]);
    let agent = client(&mut h, "agent");
    let far = outside(&h, "far.txt", "");
    let later = far.with_file_name("later.txt");
    let (link, settings, folder) = (h.path("link.txt"), h.path("settings"), h.path("folder"));
    if !ned_platform::test_tools::symlink_or_skip(&later, &link) {
        return;
    }
    for (target, link) in [
        (far.with_file_name(".env.later"), &settings),
        (far.with_file_name("no-such-folder"), &folder),
        (h.path("round/x"), &h.path("there")),
        (h.path("there/y"), &h.path("round")),
    ] {
        assert!(ned_platform::test_tools::symlink_or_skip(&target, link));
    }
    for (path, leads_to) in [(link, "elsewhere"), (folder.join("new.txt"), "no-such-folder")] {
        let pending = send(&mut h, &agent, "file.open", json!({ "path": path }));
        assert!(asked(&mut h, "wants file.open"), "{path:?}: {}", h.screen());
        assert!(screen_shows(&mut h, leads_to), "{path:?}: {}", h.screen());
        answer(&mut h, "deny");
        assert_eq!(ended(&mut h, pending), "permission_denied", "{path:?}");
    }
    assert_eq!(
        refused(&mut h, &agent, "file.open", json!({ "path": settings })),
        "permission_denied"
    );
    // The links form a cycle. The call must return even though it cannot resolve the path.
    let round = h.path("there");
    attempt(&mut h, &agent, "file.open", json!({ "path": round }));
}

#[track_caller]
fn review_beside(h: &mut Harness, known: Option<u64>) -> u64 {
    let find = |h: &Harness| {
        h.core()
            .read(|r| {
                let mut buffers = r.editor().buffers.iter();
                buffers.find_map(|(id, b)| {
                    let id = id.to_wire();
                    (b.name().starts_with("proposal: ") && Some(id) != known).then_some(id)
                })
            })
            .expect("outside update")
    };
    let shown = h.wait_for(|h| find(h).is_some(), std::time::Duration::from_secs(5));
    assert!(shown.is_ok(), "no review: {}", h.screen());
    h.settle();
    find(h).expect("the review")
}

fn select_text(h: &mut Harness, buffer: u64, end: &str) {
    let id = ned_base::BufferId::from_wire(buffer).expect("a buffer");
    h.update(|cx| {
        let ed = cx.editor();
        let view = ed.view_showing(id).expect("shown");
        ned_core::view::ops::select(ed, view).expect("selected");
        let text = ed.buffers.get(id).expect("the buffer").text();
        let head = text.slice(0..text.len()).to_cow().find(end).expect("the text");
        let sels = &mut ed.views.get_mut(view).expect("the window").sels;
        sels.set(
            0,
            ned_text::Selection {
                mark: Some(0),
                ..ned_text::Selection::at(head)
            },
        );
        sels.set_region(ned_text::RegionState::Active);
    });
    h.settle();
}

#[test]
fn the_review_of_a_file_outside_the_project_gives_no_agent_the_files_text() {
    for method in ["file.write", "review.propose"] {
        let (mut h, _) = started(&[("in.txt", "in the project\n")]);
        let user = client(&mut h, "user");
        let agent = client_with(&mut h, json!({ "class": "agent", "session": 7 }));
        let lines: String = (1..=20)
            .map(|n| format!("line {n} of another project\n"))
            .collect();
        let path = outside(&h, "notes.txt", &lines);
        let new = lines.replace("line 1 ", "first ").replace("line 20 ", "last ");
        let pending = send(&mut h, &agent, method, json!({ "path": path, "text": new }));
        assert!(screen_shows(&mut h, "waits for review"), "{}", h.screen());
        assert!(!h.screen().contains("wants"), "the review is the question");
        let review = review_beside(&mut h, None);
        let read = json!({ "buffer": review });
        let shown = text(&field(&ok(&mut h, &user, "buffer.read", read.clone()), "text"));
        assert!(shown.contains("-line 1 of another project"), "{shown}");
        assert_eq!(
            refused(&mut h, &agent, "buffer.read", read.clone()),
            "permission_denied"
        );
        select_text(&mut h, review, "+first");
        let selected = |h: &mut Harness, client: &Value| {
            text(&field(&ok(h, client, "selection.get", json!({})), "text"))
        };
        assert!(selected(&mut h, &user).contains("-line 1 of another project"));
        assert_eq!(selected(&mut h, &agent), "");
        // A review of a review can quote the same protected text.
        let Value::Int(revision) = field(&ok(&mut h, &user, "buffer.read", read), "revision") else {
            panic!("a revision");
        };
        let edit = json!({
            "buffer": review, "base_revision": revision,
            "edits": [{ "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 8, "character": 0 } }, "text": "" }]
        });
        let second = send(&mut h, &agent, "buffer.edit", edit);
        let again = review_beside(&mut h, Some(review));
        let shown = text(&field(
            &ok(&mut h, &user, "buffer.read", json!({ "buffer": again })),
            "text",
        ));
        assert!(shown.contains("line 1 of another project"), "{shown}");
        assert_eq!(
            refused(&mut h, &agent, "buffer.read", json!({ "buffer": again })),
            "permission_denied"
        );
        h.update(|cx| {
            let id = ned_base::BufferId::from_wire(again).expect("a buffer");
            cx.editor().kill_buffer(id);
        });
        assert_eq!(ended(&mut h, second), "user_rejected");
        h.update(|cx| {
            let id = ned_base::BufferId::from_wire(review).expect("a buffer");
            let ed = cx.editor();
            let frame = ed.focused_frame().expect("a frame");
            let view = ed.focused_view(frame).expect("a window");
            ned_core::view::ops::show(ed, view, id).expect("shown");
        });
        select_text(&mut h, review, "+first");
        for command in ["review.keep", "review.finish"] {
            h.keys("M-x").type_text(command).keys("RET").settle();
        }
        // A partial acceptance must not reveal the rest of the file to the agent.
        let done = api::call(&mut h, "wait", vec![pending]).expect("answered");
        let result = field(&done, "result");
        assert!(!format!("{result:?}").contains("another project"), "{result:?}");
        if method == "review.propose" {
            assert_eq!(text(&field(&result, "outcome")), "partial", "{done:?}");
        }
        let written = std::fs::read_to_string(&path).expect("the file");
        assert!(
            written.contains("first of") && written.contains("line 20 of"),
            "{written}"
        );
        let inside = h.path("in.txt");
        let _pending = send(&mut h, &agent, method, json!({ "path": inside, "text": "x\n" }));
        let review = review_beside(&mut h, None);
        let shown = ok(&mut h, &agent, "buffer.read", json!({ "buffer": review }));
        assert!(
            text(&field(&shown, "text")).contains("-in the project"),
            "{shown:?}"
        );
    }
}

#[test]
fn an_agent_reaches_another_host_only_when_the_user_agrees() {
    let (mut h, _) = started(&[]);
    let agent = client(&mut h, "agent");
    let path = "/ssh:nowhere.invalid:/etc/app.conf";
    for (method, params) in [
        ("file.open", json!({ "path": path })),
        ("editor.wait", json!({ "path": path })),
        ("file.write", json!({ "path": path, "text": "x\n" })),
        ("review.propose", json!({ "path": path, "text": "x\n" })),
        ("checkpoint.list", json!({ "path": path })),
    ] {
        // Windows treats SSH names as relative paths for these methods.
        if ned_platform::RUNNING_ON_WINDOWS && ["review.propose", "checkpoint.list"].contains(&method) {
            assert_eq!(refused(&mut h, &agent, method, params), "invalid_argument");
            continue;
        }
        let pending = send(&mut h, &agent, method, params);
        assert!(
            asked(&mut h, &format!("wants {method} /ssh:nowhere.invalid:")),
            "{method}: {}",
            h.screen()
        );
        answer(&mut h, "deny");
        assert_eq!(ended(&mut h, pending), "permission_denied", "{method}");
    }
    let key = "/ssh:nowhere.invalid:/home/u/.ssh/config";
    assert_eq!(
        refused(&mut h, &agent, "file.open", json!({ "path": key })),
        "permission_denied"
    );
    assert!(!h.screen().contains("wants"), "{}", h.screen());
}

#[test]
fn the_editors_of_an_agents_programs_open_without_a_question() {
    // Claude uses a temporary prompt file. Git keeps linked worktree messages in the main repository.
    let (mut h, _) = started(&[]);
    let agent = client(&mut h, "agent");
    let scratch = ned_platform::test_tools::Scratch::new("agent-prompt").expect("a scratch directory");
    let prompt = scratch.join("prompt.md");
    std::fs::write(&prompt, "draft\n").expect("written");
    let git = h.isolation().root().join("main/.git/worktrees/x");
    std::fs::create_dir_all(&git).expect("a git directory");
    let message = git.join("COMMIT_EDITMSG");
    std::fs::write(&message, "\n# message\n").expect("written");
    for path in [prompt, message] {
        let pending = send(&mut h, &agent, "editor.wait", json!({ "path": path }));
        api::call(&mut h, "wait_session", vec![Value::Int(5000)]).expect("a session");
        let finished = h.update(|cx| {
            let b = cx.editor().buffers.visiting(&path).expect("the buffer");
            ned_core::edit_session::finish(cx, b, ned_core::edit_session::EditEnd::Finished)
        });
        assert!(finished.is_ok(), "{finished:?}");
        assert_eq!(ended(&mut h, pending), "", "{path:?}");
    }
    let far = outside(&h, "far.txt", "another project's\n");
    let link = git.join("MERGE_MSG");
    if !ned_platform::test_tools::symlink_or_skip(&far, &link) {
        return;
    }
    let pending = send(&mut h, &agent, "editor.wait", json!({ "path": link }));
    assert!(asked(&mut h, "wants editor.wait"), "{}", h.screen());
    answer(&mut h, "deny");
    assert_eq!(ended(&mut h, pending), "permission_denied");
    assert!(!visited(&mut h, "MERGE_MSG") && !visited(&mut h, "far.txt"));
}

#[test]
fn an_agents_question_says_who_asks_and_takes_no_key_until_the_user_answers_it() {
    let (mut h, _) = started(&[]);
    let agent = client(&mut h, "agent");
    let question = json!({ "question": "Password for 'https://host': " });
    let pending = send(&mut h, &agent, "prompt.ask", question.clone());
    assert!(asked(&mut h, "asks: Password for"), "{}", h.screen());
    assert!(h.screen().contains("agent"), "{}", h.screen());
    h.type_text("still typing");
    assert_eq!(h.buffer("scratch"), "still typing", "no key is taken");
    assert!(waiting(&mut h, &pending));
    answer(&mut h, "answer");
    let label = h.buffer("Minibuf-1");
    assert!(
        label.starts_with("agent") && label.contains("asks: Password for"),
        "{label}"
    );
    h.type_text("no");
    h.keys("RET");
    let done = api::call(&mut h, "wait", vec![pending]).expect("answered");
    assert_eq!(text(&field(&field(&done, "result"), "answer")), "no");
    let pending = send(&mut h, &agent, "prompt.ask", question);
    assert!(asked(&mut h, "asks: Password for"), "{}", h.screen());
    answer(&mut h, "dismiss");
    assert_eq!(ended(&mut h, pending), "user_rejected");
}

#[test]
fn a_call_too_long_for_the_question_is_shown_whole_before_it_can_be_allowed() {
    let (mut h, _) = started(&[]);
    let agent = client(&mut h, "agent");
    let long = format!("{}THE-END", "harmless ".repeat(60));
    let pending = send(&mut h, &agent, "kill.new", json!({ "text": long }));
    assert!(asked(&mut h, "wants kill.new"), "{}", h.screen());
    assert!(offered(&mut h, "show|deny"), "{}", h.screen());
    assert!(!h.screen().contains("allow"), "not offered yet: {}", h.screen());
    answer(&mut h, "show");
    assert!(offered(&mut h, "allow|always|deny"), "{}", h.screen());
    assert!(
        screen_shows(&mut h, "THE-END"),
        "the whole call shows: {}",
        h.screen()
    );
    assert!(waiting(&mut h, &pending), "showing it allows nothing");
    answer(&mut h, "allow");
    assert_eq!(ended(&mut h, pending), "");
    assert_eq!(
        h.update(|cx| cx.editor().kill.current().map(|k| k.joined().to_string())),
        Some(long)
    );
    assert!(!visited(&mut h, "Agent call"), "it goes with the answer");
    h.update(|cx| {
        let logged: Vec<_> = cx
            .editor()
            .messages
            .lines()
            .filter(|line| line.contains(" wants kill.new"))
            .collect();
        assert_eq!(logged.len(), 2, "{logged:?}");
        assert!(
            logged.iter().all(|line| line.ends_with(" wants kill.new")),
            "{logged:?}"
        );
    });
    let short = send(&mut h, &agent, "kill.new", json!({ "text": "short" }));
    assert!(offered(&mut h, "allow|always|deny"), "{}", h.screen());
    answer(&mut h, "deny");
    assert_eq!(ended(&mut h, short), "permission_denied");
}

#[test]
fn starting_an_agent_names_the_command_that_runs_and_always_covers_only_that_one() {
    // Leave room for the PID and a long directory name.
    let (mut h, _) = started_in(&[], 40);
    let agent = client_with(&mut h, json!({ "class": "agent", "session": 7 }));
    let dir = h.fixture().dir().to_path_buf();
    let start = |marker: &str| json!({ "kind": "claude", "cwd": dir, "wait": false, "argv": ["sh", "-c", format!("touch {marker}")] });
    let pending = send(&mut h, &agent, "agent.start", start("one"));
    assert!(asked(&mut h, "wants agent.start claude"), "{}", h.screen());
    assert!(screen_shows(&mut h, "sh -c 'touch one'"), "{}", h.screen());
    answer(&mut h, "always");
    api::call(&mut h, "wait", vec![pending]).expect("answered");
    let other = send(&mut h, &agent, "agent.start", start("two"));
    assert!(
        asked(&mut h, "sh -c 'touch two'"),
        "another command asks again: {}",
        h.screen()
    );
    answer(&mut h, "deny");
    assert_eq!(ended(&mut h, other), "permission_denied");
    let again = attempt(&mut h, &agent, "agent.start", start("one"));
    assert_ne!(text(&field(&field(&again, "error"), "kind")), "permission_denied");
    assert!(!h.path("two").exists());
    // Even calls covered by `always` must be logged without exposing command-line secrets.
    let decisions = audited(&mut h);
    assert_eq!(
        decisions
            .iter()
            .filter(|d| d.starts_with("agent.start claude: "))
            .count(),
        3,
        "{decisions:?}"
    );
    assert!(!decisions.iter().any(|d| d.contains("touch")), "{decisions:?}");
    // `argv` would silently override `args`.
    let both = json!({ "kind": "claude", "args": ["--resume"], "argv": ["sh", "-c", "true"], "wait": false });
    assert_eq!(refused(&mut h, &agent, "agent.start", both), "invalid_argument");
}
