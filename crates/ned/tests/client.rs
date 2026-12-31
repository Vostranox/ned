// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Run the real `ned` binary against the headless editor's server.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::io::Write as _;
use std::process::Command;
use std::sync::Arc;

use ned_api::methods::from_json;
use ned_app::headless::ext::api;
use ned_app::headless::{Harness, HarnessOpts};
use ned_core::value::Value;
use serde_json::json;

const NED: &str = env!("CARGO_BIN_EXE_ned");

fn git_env() -> serde_json::Value {
    json!({
        "GIT_CONFIG_GLOBAL": "/dev/null",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_AUTHOR_NAME": "Research Bot",
        "GIT_AUTHOR_EMAIL": "research@example.invalid",
        "GIT_COMMITTER_NAME": "Research Bot",
        "GIT_COMMITTER_EMAIL": "research@example.invalid",
    })
}

fn started(files: &[(&str, &str)]) -> (Harness, Value) {
    let mut h = Harness::new(HarnessOpts {
        services: api::services(),
        files: files
            .iter()
            .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
            .collect(),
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

fn spawn(h: &mut Harness, argv: &[&str], opts: serde_json::Value) -> Value {
    let argv = Value::List(argv.iter().map(|a| Value::Str(Arc::from(*a))).collect());
    api::call(h, "spawn", vec![argv, from_json(&opts)]).expect("the process starts")
}

fn finished(h: &mut Harness, n: Value) -> Value {
    api::call(h, "wait_process", vec![n, Value::Int(20_000)]).expect("the process ends")
}

fn run(h: &mut Harness, argv: &[&str], opts: serde_json::Value) -> Value {
    let n = spawn(h, argv, opts);
    finished(h, n)
}

fn code(done: &Value) -> Option<i64> {
    match field(done, "code") {
        Value::Int(code) => Some(code),
        _ => None,
    }
}

#[test]
fn bad_options_and_extra_operands_are_refused_before_contacting_the_editor() {
    let scratch = ned_platform::test_tools::Scratch::new("bad-options").unwrap();
    let socket = ned_platform::ipc::instance::endpoint(&scratch, "missing");
    for args in [
        &["checkpoint", "restore", "--label", "X"][..],
        &["checkpoint", "create", "--patch"],
        &["ping", "--modified"],
        &["agent", "list", "--timeout", "1"],
        &["agent", "get", "s", "--text"],
        &["propose", "a", "--", "b"],
        &["ping", "--", "x"],
        &["checkpoint", "list", "--", "x"],
        &["review", "--", "x"],
        &["-", "--", "x"],
        &["-c", "--terminal", "--=value"],
    ] {
        let out = Command::new(NED)
            .arg("--socket")
            .arg(socket.as_os_str())
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
    }
}

#[test]
fn unreadable_stdin_fails_without_printing_usage() {
    if !ned_platform::test_tools::unix_only("a directory can be opened as stdin") {
        return;
    }
    let scratch = ned_platform::test_tools::Scratch::with_prefix("input").unwrap();
    let socket = ned_platform::ipc::instance::endpoint(&scratch, "missing");
    for args in [
        &["mcp"][..],
        &["agent", "prompt", "1", "-"],
        &["locations"],
        &["-"],
        &["put"],
    ] {
        let out = Command::new(NED)
            .args(args)
            .env("NED_SOCKET", socket.as_os_str())
            .stdin(std::fs::File::open(&scratch).unwrap())
            .output()
            .unwrap();
        let error = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {error}");
        assert!(
            !error.is_empty() && !error.contains("Usage:"),
            "{args:?}: {error}"
        );
    }
}

#[tokio::test]
async fn locations_stops_when_the_editor_closes_with_stdin_still_open() {
    use ned_platform::ipc::{Listener, instance};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    let scratch = ned_platform::test_tools::Scratch::with_prefix("loc").unwrap();
    let socket = instance::endpoint(&scratch, "stream");
    let listener = Listener::bind(&socket).unwrap();
    let mut command = Command::new(NED);
    command
        .arg("locations")
        .env("NED_SOCKET", socket.as_os_str())
        .env_remove("NED_TOKEN")
        .stdin(std::process::Stdio::piped());
    let mut child = ned_base::spawn_lock::spawn(&mut command).unwrap();
    let mut input = child.stdin.take().unwrap();
    writeln!(input, "f.rs:1: error").unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut line = String::new();
        BufReader::new(read).read_line(&mut line).await.unwrap();
        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["params"]["more"], true);
        let reply = json!({"jsonrpc":"2.0","id":request["id"],"result":{"buffer":1}});
        write.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
        drop(write);
        let status = tokio::task::spawn_blocking(move || child.wait())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status.code(), Some(1));
    })
    .await
    .expect("the producer is still connected");
}

#[test]
fn mcp_reports_a_closed_output_while_the_agent_keeps_sending_requests() {
    use std::io::{BufRead as _, Read as _};
    use std::time::{Duration, Instant};
    const HANG: Duration = Duration::from_secs(120);
    let mut child = Command::new(NED)
        .arg("mcp")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let errors = child.stderr.take().unwrap();
    let (reported, report) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut said = String::new();
        let _ = std::io::BufReader::new(errors).read_to_string(&mut said);
        let _ = reported.send(said);
    });
    input
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"tools/list\",\"id\":1}\n")
        .unwrap();
    // Close stdout before signaling the first reply.
    let output = child.stdout.take().unwrap();
    let (sent, replied) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut first = String::new();
        let read = std::io::BufReader::new(output)
            .read_line(&mut first)
            .map(|_| first);
        let _ = sent.send(read);
    });
    let first = replied.recv_timeout(HANG).expect("the first reply").unwrap();
    assert!(first.contains("\"id\":1"), "{first:?}");
    // Keep stdin open to isolate write failures. Keep sending requests because a process
    // that inherits the read end can delay the broken pipe.
    let feeder = std::thread::spawn(move || {
        for id in 2_u64.. {
            let request = format!("{{\"jsonrpc\":\"2.0\",\"method\":\"tools/list\",\"id\":{id}}}\n");
            if input.write_all(request.as_bytes()).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    let hang = Instant::now() + HANG;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= hang {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("the writer did not report the closed pipe");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    feeder.join().unwrap();
    let said = report.recv_timeout(HANG).expect("the report");
    assert_eq!(child.wait().unwrap().code(), Some(1), "{said}");
    assert!(said.contains("ned mcp: "), "{said}");
}

#[test]
fn an_observing_hook_stops_even_while_the_agent_holds_stdin_open() {
    use std::time::{Duration, Instant};
    let mut child = Command::new(NED)
        .args(["hook", "claude", "Stop"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut pipe = child.stdin.take().unwrap();
    pipe.write_all(br#"{"tool_input":{"content":"unfinished"#)
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(4);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            drop(pipe);
            child.wait().unwrap();
            panic!("reading the input outlasted the hook's budget");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let done = child.wait_with_output().unwrap();
    assert!(done.status.success() && done.stdout.is_empty(), "{done:?}");
}

#[test]
fn waiting_clients_release_their_launch_directory_before_the_editor_answers() {
    use ned_platform::ipc::{Listener, instance};
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    if !ned_platform::RUNNING_ON_WINDOWS {
        return;
    }
    let scratch = ned_platform::test_tools::Scratch::new("waiting-clients").unwrap();
    let dir = scratch.join("project");
    let moved = scratch.join("moved");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("new.txt"), "proposal").unwrap();
    let endpoint = instance::endpoint(&scratch, "wait");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let listener = Listener::bind(&endpoint).unwrap();
        for (args, method, input) in [
            (&["agent", "wait", "1"][..], "agent.wait", None),
            (&["agent", "prompt", "1", "-"], "agent.prompt", Some("hello")),
            (&["review", "--wait"], "review.open", None),
            (
                &["propose", "old.txt", "--from", "new.txt"],
                "review.propose",
                None,
            ),
            (&["propose", "old.txt"], "review.propose", Some("proposal")),
            (&["call", "instance.info"], "instance.info", None),
            (&["call", "instance.info", "-"], "instance.info", Some("{}")),
            (&["call", "instance.info"], "initialize", None),
            (&["-"], "buffer.create", Some("hello")),
            (&["put"], "kill.new", Some("hello")),
            (&["locations"], "locations.show", Some("a.rs:1: hello")),
            (&["hook", "claude", "UserPromptSubmit"], "agent.hook", Some("{}")),
        ] {
            let mut command = Command::new(NED);
            command
                .env("NED_SOCKET", endpoint.as_os_str())
                .args(args)
                .env_remove("NED_TOKEN")
                .current_dir(&dir)
                .stdin(std::process::Stdio::piped());
            if method == "initialize" {
                command.env("NED_TOKEN", "test-client");
            }
            let mut client = ned_base::spawn_lock::spawn(&mut command).unwrap();
            if let Some(input) = input {
                // The client may still be starting. Withhold stdin until the directory is free.
                let deadline = Instant::now() + Duration::from_secs(10);
                while let Err(err) = std::fs::rename(&dir, &moved) {
                    assert!(Instant::now() < deadline, "{method} reading stdin: {err}");
                    std::thread::sleep(Duration::from_millis(10));
                }
                std::fs::rename(&moved, &dir).unwrap();
                client.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
            }
            let (request, mut reader, mut connection) =
                tokio::time::timeout(Duration::from_secs(10), async {
                    let (stream, _) = listener.accept().await.unwrap();
                    let (reader, writer) = stream.into_split();
                    let mut line = String::new();
                    let mut reader = BufReader::new(reader);
                    reader.read_line(&mut line).await.unwrap();
                    (
                        serde_json::from_str::<serde_json::Value>(&line).unwrap(),
                        reader,
                        writer,
                    )
                })
                .await
                .expect("client request");
            assert_eq!(request["method"], method);
            if method == "buffer.create" {
                assert_eq!(
                    std::path::Path::new(request["params"]["cwd"].as_str().unwrap()),
                    dir
                );
            } else if method == "locations.show" {
                let path = request["params"]["items"][0]["path"].as_str().unwrap();
                assert_eq!(std::path::Path::new(path), dir.join("a.rs"));
            } else if method == "review.propose" {
                assert_eq!(request["params"]["text"], "proposal");
                let path = ned_platform::path::shown(&dir.join("old.txt")).into_owned();
                assert_eq!(request["params"]["path"], path);
            } else if method == "review.open" {
                assert_eq!(
                    std::path::Path::new(request["params"]["path"].as_str().unwrap()),
                    dir
                );
            }
            assert!(client.try_wait().unwrap().is_none());
            std::fs::rename(&dir, &moved).unwrap_or_else(|err| panic!("{method}: {err}"));
            std::fs::rename(&moved, &dir).unwrap();
            let mut reply = json!({"jsonrpc": "2.0", "id": request["id"]});
            if method == "initialize" {
                // Refuse the token so the client stops after the handshake.
                reply["error"] = json!({"code": -32602, "message": "unknown token"});
            } else {
                reply["result"] =
                    json!({"finished": true, "outcome": "accepted", "buffer":1, "name":"stdin"});
            }
            connection
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
            if method == "locations.show" {
                let mut line = String::new();
                tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut line))
                    .await
                    .expect("the final batch")
                    .unwrap();
                let last: serde_json::Value = serde_json::from_str(&line).unwrap();
                assert_eq!(last["params"]["buffer"], 1);
                reply["id"] = last["id"].clone();
                connection
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
            }
            assert_eq!(
                client.wait().unwrap().success(),
                method != "initialize",
                "{method}"
            );
        }
    });
}

#[test]
fn a_job_may_not_list_buffers_but_the_users_terminal_may() {
    let (mut h, _) = started(&[]);
    let done = run(&mut h, &[NED, "buffers"], json!({}));
    assert_eq!(code(&done), Some(1));
    let done = run(&mut h, &[NED, "buffers"], json!({ "as": "terminal" }));
    assert_eq!(code(&done), Some(0), "{done:?}");
    assert!(text(&field(&done, "stdout")).contains("scratch"));
    // A command the user typed, such as a compilation, inherits the user's access.
    let done = run(&mut h, &[NED, "buffers"], json!({ "as": "command" }));
    assert_eq!(code(&done), Some(0), "{done:?}");
    assert!(text(&field(&done, "stdout")).contains("scratch"));
}

#[test]
fn an_explicit_missing_socket_never_hands_a_file_or_frame_to_the_running_editor() {
    let (mut h, _) = started(&[]);
    for args in [vec!["missing.txt"], vec!["-c"], vec!["--wait", "missing.txt"]] {
        let mut argv = vec![NED, "--socket", "/nonexistent/ned/explicit.sock"];
        argv.extend(args);
        let done = run(&mut h, &argv, json!({ "as": "terminal" }));
        assert_eq!(code(&done), Some(3), "{done:?}");
    }
}

#[test]
fn git_commit_with_ned_edit_completes_on_c_c_c_c() {
    let (mut h, server) = started(&[("repo/file.txt", "content\n")]);
    assert!(
        field(&server, "edit").as_str().is_some(),
        "the ned-edit helper: {server:?}"
    );
    let repo = h.path("repo").display().to_string();
    let git = json!({ "dir": repo, "env": git_env() });
    assert_eq!(code(&run(&mut h, &["git", "init", "-q"], git.clone())), Some(0));
    assert_eq!(
        code(&run(&mut h, &["git", "add", "file.txt"], git.clone())),
        Some(0)
    );
    let commit = spawn(&mut h, &["git", "commit", "-q"], git.clone());
    let opened = api::call(&mut h, "wait_session", vec![Value::Int(20_000)]).expect("the message opens");
    assert_eq!(text(&opened), "COMMIT_EDITMSG");
    h.update(|cx| {
        let b = cx
            .editor()
            .buffers
            .by_name("COMMIT_EDITMSG")
            .expect("the message buffer");
        cx.edit(b)
            .and_then(|mut tx| tx.insert(0, "Fix the frobnicator\n"))
            .expect("typed");
    });
    h.keys("C-c C-c");
    let done = finished(&mut h, commit);
    assert_eq!(code(&done), Some(0), "{done:?}");
    let log = run(&mut h, &["git", "log", "-1", "--format=%s"], git);
    assert_eq!(text(&field(&log, "stdout")), "Fix the frobnicator\n");
}

#[test]
fn an_explicit_wait_position_saves_the_resolved_file() {
    let (mut h, _) = started(&[("main.cpp", "one\ntwo\nthree\n")]);
    let path = h.path("main.cpp");
    let located = format!("{}:10", ned_platform::path::shown(&path));
    let editing = spawn(&mut h, &[NED, "--wait", "+3", &located], json!({}));
    let opened = api::call(&mut h, "wait_session", vec![Value::Int(20_000)]).expect("the file opens");
    assert_eq!(text(&opened), "main.cpp");
    h.update(|cx| {
        let ed = cx.editor();
        let b = ed.buffers.visiting(&path).expect("base file");
        let view = ed.view_showing(b).expect("shown");
        let at = ed.views[view].sels.primary().head;
        assert_eq!(at, 8);
        cx.edit(b)
            .and_then(|mut tx| tx.insert(at, "edited "))
            .expect("insert");
    });
    h.keys("C-c C-c");
    assert_eq!(code(&finished(&mut h, editing)), Some(0));
    assert_eq!(
        std::fs::read_to_string(&path).expect("saved"),
        "one\ntwo\nedited three\n"
    );
    assert!(!std::path::Path::new(&located).exists());
}

#[test]
fn ned_edit_announces_the_file_and_fails_when_cancelled() {
    let (mut h, server) = started(&[("notes.md", "x\n")]);
    let edit = text(&field(&server, "edit"));
    let path = ned_platform::path::shown(&h.path("notes.md")).into_owned();
    let editing = spawn(&mut h, &[&edit, &path], json!({}));
    api::call(&mut h, "wait_session", vec![Value::Int(20_000)]).expect("the file opens");
    h.keys("C-c C-k");
    let done = finished(&mut h, editing);
    assert_eq!(code(&done), Some(1), "{done:?}");
    assert_eq!(
        text(&field(&done, "stderr")),
        format!("\nNED-EDITOR: OPEN {path}\n\nNED-EDITOR: FINISHED\n\nNED-EDITOR: CANCELLED\n"),
        "the markers on lines of their own: the user cancelled"
    );
}

fn diff_lines(bytes: usize) -> String {
    let line = "+    let streamed = visit::find(core, view, &path, leaving).await?;\n";
    line.repeat(bytes / line.len() + 1)
}

#[test]
fn ned_edit_waits_for_the_user_on_a_large_file() {
    // A verbose commit message streams in parts. The session must wait for the last one.
    let diff = diff_lines(2 << 20);
    let message = format!("\n# Please enter the commit message for your changes.\n{diff}");
    let (mut h, server) = started(&[("COMMIT_EDITMSG", &message)]);
    let edit = text(&field(&server, "edit"));
    let path = h.path("COMMIT_EDITMSG");
    let path = ned_platform::path::shown(&path).into_owned();
    let editing = spawn(&mut h, &[&edit, &path], json!({}));
    let opened = api::call(&mut h, "wait_session", vec![Value::Int(20_000)]);
    let Ok(opened) = opened else {
        panic!("the file opens: {:?}", finished(&mut h, editing));
    };
    assert_eq!(text(&opened), "COMMIT_EDITMSG");
    h.update(|cx| {
        let b = cx
            .editor()
            .buffers
            .by_name("COMMIT_EDITMSG")
            .expect("the message buffer");
        cx.edit(b)
            .and_then(|mut tx| tx.insert(0, "Stream the message"))
            .expect("typed once the file is in");
    });
    h.keys("C-c C-c");
    let done = finished(&mut h, editing);
    assert_eq!(code(&done), Some(0), "{done:?}");
    assert_eq!(
        text(&field(&done, "stderr")),
        format!("\nNED-EDITOR: OPEN {path}\n\nNED-EDITOR: FINISHED\n")
    );
    let saved = std::fs::read_to_string(&path).expect("the message file");
    assert!(saved.ends_with(&diff), "the full streamed diff was saved");
    assert!(
        saved.starts_with("Stream the message\n\n# Please enter"),
        "the message, git-commit's blank line once the last part was in: {:?}",
        &saved[..80]
    );
}

#[test]
fn askpass_prints_what_the_user_typed() {
    let (mut h, server) = started(&[]);
    let askpass = text(&field(&server, "askpass"));
    let asking = spawn(&mut h, &[&askpass, "Password for 'https://host': "], json!({}));
    let shown = api::call(
        &mut h,
        "wait_screen",
        vec![Value::Str(Arc::from("Password for")), Value::Int(20_000)],
    );
    assert_eq!(shown, Ok(Value::Bool(true)), "{}", h.screen());
    h.keys("s 3 c r e t RET");
    let done = finished(&mut h, asking);
    assert_eq!(code(&done), Some(0), "{done:?}");
    assert_eq!(text(&field(&done, "stdout")), "s3cret\n");
}

fn typed_in_a_terminal(h: &mut Harness, script: &str, dir: &std::path::Path) -> Value {
    let dir = dir.display().to_string();
    run(
        h,
        &["sh", "-c", script, NED],
        json!({ "as": "terminal", "dir": dir }),
    )
}

fn run_shell(h: &mut Harness, shell: &str, script: &str) -> Value {
    let clean = match shell {
        "fish" => "--no-config",
        "zsh" => "-f",
        _ => "--norc",
    };
    let bin = std::path::Path::new(NED)
        .parent()
        .expect("the binary's directory");
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(std::iter::once(bin.to_owned()).chain(std::env::split_paths(&path)))
        .expect("the test PATH");
    run(
        h,
        &[shell, clean, "-c", script],
        json!({ "as": "terminal", "env": { "PATH": path.to_string_lossy() } }),
    )
}

fn selected(h: &mut Harness) -> (String, std::path::PathBuf) {
    h.update(|cx| {
        let ed = cx.editor();
        let view = ed
            .focused_frame()
            .and_then(|f| ed.frames.get(f))
            .and_then(|f| f.tab())
            .map(|tab| tab.selected)
            .expect("a selected window");
        let b = ed.views.get(view).expect("the window").buffer;
        let buffer = ed.buffers.get(b).expect("its buffer");
        (buffer.name().to_string(), buffer.dir.clone())
    })
}

fn spawned_by_an_agent(h: &mut Harness, script: &str) -> Value {
    let dir = h.fixture().dir().display().to_string();
    spawn(
        h,
        &["sh", "-c", script, NED],
        json!({ "as": "agent", "dir": dir }),
    )
}

fn asked(h: &mut Harness, text: &str) -> bool {
    api::call(
        h,
        "wait_screen",
        vec![Value::Str(Arc::from(text)), Value::Int(5000)],
    ) == Ok(Value::Bool(true))
}

fn answer(h: &mut Harness, choice: &str) {
    h.keys("M-x");
    h.type_text("notify.act");
    h.keys("RET");
    h.type_text(choice);
    h.keys("RET");
}

fn newest_kill(h: &mut Harness) -> Option<String> {
    h.update(|cx| cx.editor().kill.current().map(|k| k.joined().to_string()))
}

#[test]
fn an_agent_is_asked_before_a_kill_and_its_text_shows_aside() {
    let (mut h, _) = started(&[]);
    h.update(|cx| ned_core::kill::kill_new(cx, ned_core::kill::KillEntry::text("password\n")));
    // A kill can contain a password, so even reading it requires consent.
    let n = spawned_by_an_agent(&mut h, "\"$0\" yank");
    assert!(asked(&mut h, "wants kill.get"), "asked first");
    answer(&mut h, "deny");
    let done = finished(&mut h, n);
    assert_eq!(code(&done), Some(1), "{done:?}");
    assert_eq!(text(&field(&done, "stdout")), "", "nothing read");
    assert!(
        text(&field(&done, "stderr")).contains("denied by the user"),
        "{done:?}"
    );
    let n = spawned_by_an_agent(&mut h, "printf x | \"$0\" put");
    assert!(asked(&mut h, "wants kill.new"), "asked first");
    answer(&mut h, "deny");
    let done = finished(&mut h, n);
    assert_eq!(code(&done), Some(1), "{done:?}");
    assert_eq!(newest_kill(&mut h).as_deref(), Some("password\n"), "unchanged");

    let before = selected(&mut h).0;
    let n = spawned_by_an_agent(&mut h, "printf x | \"$0\" - --title notes");
    let done = finished(&mut h, n);
    assert_eq!(code(&done), Some(0), "{done:?}");
    assert_eq!(h.buffer("notes"), "x");
    assert_eq!(selected(&mut h).0, before, "the selected window is the user's");
}

#[test]
fn only_a_real_loss_ends_events() {
    let (mut h, _) = started(&[]);
    h.update(|cx| {
        for name in ["events.lost", "test.after"] {
            let kind = ned_core::event::kinds::EventKind::custom(name).expect("a custom event");
            cx.emit(kind, None, Vec::new());
        }
    });
    let dir = h.fixture().dir().to_path_buf();
    let heard = |done: &Value| -> Vec<(String, String)> {
        let out = text(&field(done, "stdout"));
        let lines = out
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("a JSON line"));
        let word = |v: &serde_json::Value| v.as_str().unwrap_or_default().to_owned();
        lines.map(|e| (word(&e["kind"]), word(&e["name"]))).collect()
    };
    let script = "\"$0\" events --since 0 --name events --name test > heard & ned=$!
        until grep -q test.after heard; do kill -0 $ned || break; sleep 0.05; done
        kill $ned; cat heard";
    let done = typed_in_a_terminal(&mut h, script, &dir);
    let event = |name: &str| ("event".to_owned(), name.to_owned());
    assert_eq!(
        heard(&done),
        [event("events.lost"), event("test.after")],
        "{done:?}"
    );

    // Publish one event past capacity so replay from zero must report a gap.
    h.update(|cx| {
        let ring = ned_api::server::ring::events(cx.editor()).expect("the ring");
        for _ in 0..=ned_api::server::ring::CAPACITY {
            ring.publish(ned_api::server::ring::ApiEvent {
                name: "test.fired".into(),
                params: ned_rpc::RawJson::null(),
            });
        }
    });
    let done = typed_in_a_terminal(&mut h, "\"$0\" events --since 0", &dir);
    assert_eq!(code(&done), Some(1), "{done:?}");
    assert_eq!(heard(&done), [("lost".to_owned(), "events.lost".to_owned())]);
}

#[test]
fn a_large_pipe_arrives_as_one_complete_buffer() {
    let (mut h, _) = started(&[]);
    let dir = h.fixture().dir().to_path_buf();
    let text = format!("{}\n", "x".repeat(1023)).repeat(3 * 1024);
    std::fs::write(dir.join("input"), &text).unwrap();
    let done = typed_in_a_terminal(&mut h, "\"$0\" - < input", &dir);
    assert_eq!(code(&done), Some(0), "{done:?}");
    assert_eq!(h.buffer("stdin"), text);
    h.update(|cx| {
        let ed = cx.editor();
        let id = ed.buffers.by_name("stdin").unwrap();
        assert!(!ed.buffers.get(id).unwrap().modified(), "no appended edits");
    });
}

#[test]
fn oversized_standard_input_leaves_no_partial_buffer_or_kill() {
    use ned_platform::test_tools::shell_output;

    let (mut h, _) = started(&[]);
    let dir = h.fixture().dir().to_path_buf();
    // Over the limit as read, and under it until escaped (a NUL is six bytes of JSON).
    // The byte read past the budget splits a two-byte character.
    std::fs::write(dir.join("large"), "é".repeat((8 << 20) + 1)).unwrap();
    std::fs::File::create(dir.join("escaped"))
        .unwrap()
        .set_len(3 << 20)
        .unwrap();
    let before = newest_kill(&mut h);
    for command in ["- < large", "- < escaped", "put < large", "put < escaped"] {
        let done = typed_in_a_terminal(&mut h, &format!("\"$0\" {command}"), &dir);
        assert_eq!(code(&done), Some(1), "{command}: {done:?}");
        // Both the terminal registration shell and the command shell can warn at startup.
        let stderr = text(&field(&done, "stderr"));
        assert_eq!(
            shell_output(shell_output(&stderr)),
            "ned: standard input is larger than ned takes (16 MiB). Redirect the output to a file and open it with `ned FILE`\n",
            "{command}: said as a line"
        );
    }
    for (command, source) in [
        ("propose old.txt --from large", "large"),
        ("agent prompt 1 - < escaped", "the request"),
    ] {
        let done = typed_in_a_terminal(&mut h, &format!("\"$0\" {command}"), &dir);
        assert_eq!(code(&done), Some(1), "{command}: {done:?}");
        let error = text(&field(&done, "stderr"));
        assert!(
            error.contains(&format!("{source} is larger than ned takes")),
            "{error}"
        );
    }
    assert!(
        h.update(|cx| cx.editor().buffers.by_name("stdin")).is_none(),
        "no prefix"
    );
    assert_eq!(newest_kill(&mut h), before, "no kill");
}

#[test]
fn shell_init_prints_functions_each_shell_reads() {
    for shell in ["fish", "bash", "zsh"] {
        let out = Command::new(NED)
            .args(["shell-init", shell])
            .output()
            .expect("ned runs");
        assert!(out.status.success(), "{shell}: {out:?}");
        let script = String::from_utf8(out.stdout).expect("text");
        for part in ["function e", "function cdn", "command ned pwd"] {
            assert!(script.contains(part), "{shell}, {part}: {script}");
        }
        // A bare `bash` on Windows can start the WSL launcher.
        let check = Command::new(ned_platform::test_tools::posix_program(shell.as_ref()))
            .arg("-n")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn();
        let mut check = match check {
            Ok(child) => child,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => panic!("{shell} -n: {err}"),
        };
        check
            .stdin
            .take()
            .expect("its input")
            .write_all(script.as_bytes())
            .expect("written");
        let checked = check.wait_with_output().expect("it ends");
        assert!(checked.status.success(), "{shell} -n: {checked:?}\n{script}");

        let (mut h, _) = started(&[("help", "one"), ("two words", "two"), ("pwd", "a\nbc")]);
        let done = run_shell(
            &mut h,
            shell,
            &format!("{script}\ne help 'two words'\ne +2:2 pwd"),
        );
        assert_eq!(code(&done), Some(0), "{shell}: {done:?}");
        assert_eq!(text(&field(&done, "stdout")), "", "{shell}: {done:?}");
        h.wait_for(
            |h| h.buffer("help") == "one" && h.buffer("two words") == "two" && h.buffer("pwd") == "a\nbc",
            std::time::Duration::from_secs(5),
        )
        .expect("e opens each file by name");
        h.update(|cx| {
            let ed = cx.editor();
            let b = ed.buffers.by_name("pwd").expect("pwd");
            ed.flush(b);
            let view = ed.view_showing(b).expect("pwd is shown");
            assert_eq!(ed.views[view].sels.primary().head, 3, "{shell} preserves +2:2");
        });
    }
    let out = Command::new(NED)
        .args(["shell-init", "tcsh"])
        .output()
        .expect("ned runs");
    assert_eq!(out.status.code(), Some(2));
}

fn refused_name(h: &mut Harness, mut ned: Command) {
    ned.stdin(std::process::Stdio::null());
    let client = std::thread::spawn(move || ned.output());
    h.wait_for(|_| client.is_finished(), std::time::Duration::from_secs(20))
        .expect("the client refuses the request");
    let out = client
        .join()
        .expect("the client thread finished")
        .expect("ned runs");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{said}");
    assert!(said.contains("not valid Unicode"), "{said}");
}

#[test]
fn a_terminal_in_a_directory_that_cannot_be_sent_opens_no_window() {
    let (mut h, server) = started(&[]);
    let dir = h.path("").join(ned_platform::test_tools::not_unicode("work", ""));
    if let Err(err) = std::fs::create_dir(&dir) {
        if ned_platform::test_tools::invalid_name_encoding(&err) {
            return;
        }
        panic!("cannot create test directory: {err}");
    }
    let socket = text(&field(&server, "socket"));
    let before = h.update(|cx| cx.editor().buffers.iter().count());
    for args in [
        &["-c", "--terminal", "--", "/bin/sh", "-c", "exit 0"][..],
        &["-c"],
        &["-"],
        &["--wait"],
    ] {
        let mut ned = Command::new(NED);
        ned.arg("--socket").arg(&socket).args(args).current_dir(&dir);
        if args == ["--wait"] {
            ned.arg(h.path("notes.txt"));
        }
        refused_name(&mut h, ned);
    }
    h.update(|cx| {
        assert_eq!(cx.editor().frames.len(), 1, "no window opened");
        assert_eq!(cx.editor().buffers.iter().count(), before, "no buffer opened");
    });
}

#[test]
fn a_name_that_is_not_unicode_is_refused_instead_of_naming_another_file() {
    let (mut h, server) = started(&[]);
    let socket = text(&field(&server, "socket"));
    let dir = h.path("");
    let name = ned_platform::test_tools::not_unicode("a", "");
    let odd = dir.join(&name);
    match std::fs::write(&odd, "odd") {
        // The file system takes only Unicode names (macOS).
        Err(err) if ned_platform::test_tools::invalid_name_encoding(&err) => {}
        written => written.expect("a file"),
    }
    let lookalike = dir.join(name.to_string_lossy().as_ref());
    std::fs::write(&lookalike, "lookalike").expect("a file");
    for command in [&["--wait"][..], &[], &["-c"], &["open"], &["read"], &["propose"]] {
        let mut ned = Command::new(NED);
        ned.arg("--socket").arg(&socket).args(command).arg(&odd);
        ned.current_dir(&dir);
        refused_name(&mut h, ned);
    }
    h.update(|cx| {
        let ed = cx.editor();
        assert_eq!(
            ed.buffers.visiting(&lookalike),
            None,
            "the other file stays closed"
        );
        assert_eq!(ed.frames.len(), 1, "and no window opened for nothing");
    });
    assert_eq!(std::fs::read_to_string(&lookalike).expect("kept"), "lookalike");
}
