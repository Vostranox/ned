// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Server smoke tests use isolated instances. The transient unit check is opt-in
//! because it starts a unit in the user's systemd manager.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod support;

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use ned_api_proto::frame::FrameListResult;
use ned_platform::autostart;
use ned_platform::ipc::instance;
use serde_json::Value;
use support::{Keyboard, Private, Sway, cli, frames, missing_tool};

const STEP: Duration = Duration::from_secs(15);

/// Only signal a PID after verifying it belongs to this check's private instance.
struct Server<'a> {
    private: &'a Private,
    sway: Option<&'a Sway>,
    probe: PathBuf,
    pid: Option<u32>,
}

impl<'a> Server<'a> {
    fn new(private: &'a Private, sway: Option<&'a Sway>) -> Server<'a> {
        Server {
            private,
            sway,
            probe: private.root().join("probe-server.txt"),
            pid: None,
        }
    }

    fn client(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(cli());
        match self.sway {
            Some(sway) => sway.client(self.private, &mut cmd),
            None => {
                self.private.isolate(&mut cmd);
                cmd.env_remove("WAYLAND_DISPLAY").env_remove("DISPLAY");
            }
        }
        cmd.args(args)
            .current_dir(self.private.project())
            .env("NED_PROBE", &self.probe)
            .env("FONTCONFIG_FILE", support::fonts_conf())
            .stdin(Stdio::null());
        cmd
    }

    fn ned(&self, args: &[&str]) -> Output {
        support::output_within(&mut self.client(args), STEP)
            .unwrap_or_else(|err| panic!("ned {args:?}: {err}"))
    }

    /// Returns `Null` on failure.
    fn call(&self, method: &str, params: &str) -> Value {
        let out = self.ned(&["call", method, params]);
        if !out.status.success() {
            eprintln!(
                "ned call {method} failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim_end()
            );
            return Value::Null;
        }
        serde_json::from_slice(&out.stdout).unwrap_or(Value::Null)
    }

    fn frame_buffers(&self) -> BTreeMap<u64, String> {
        let listed: FrameListResult =
            serde_json::from_value(self.call("frame.list", "{}")).expect("a list of frames");
        listed
            .frames
            .into_iter()
            .map(|f| (f.id, f.buffer.expect("a selected buffer")))
            .collect()
    }

    fn eval(&self, lua: &str) -> Value {
        let out = self.ned(&["--eval", lua]);
        serde_json::from_slice(&out.stdout).unwrap_or(Value::Null)
    }

    fn until_info(&self, what: &str, ready: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + STEP;
        let mut last = Value::Null;
        while Instant::now() < deadline {
            last = self.call("server.info", "{}");
            if ready(&last) {
                return last;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!("{what}: server.info says {last}");
    }

    fn start_daemon(&mut self) {
        let out = self.ned(&["--daemon"]);
        self.started(&out);
    }

    fn start_daemon_on(&mut self, file: &str) {
        let mut start = self.gui(&["--daemon", file]);
        let out = support::output_within(&mut start, STEP).expect("ned-editor --daemon returns");
        self.started(&out);
    }

    fn started(&mut self, out: &Output) {
        assert!(
            out.status.success(),
            "--daemon starts the server: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let info = self.until_info("the server answers", |info| info["pid"].is_u64());
        self.remember(&info);
    }

    fn remember(&mut self, info: &Value) {
        let pid = info["pid"]
            .as_u64()
            .and_then(|pid| u32::try_from(pid).ok())
            .unwrap_or_else(|| panic!("server.info names no pid: {info}"));
        assert!(
            self.private.owns(pid),
            "server.info answered from process {pid}, which this check did not start"
        );
        self.pid = Some(pid);
    }

    fn pid(&self) -> u32 {
        self.pid.expect("a running server")
    }

    fn signal(&self, signal: &str) {
        let pid = self.pid();
        assert!(self.private.owns(pid), "process {pid} is not this check's server");
        let status = Command::new("kill")
            .args([&format!("-{signal}"), &pid.to_string()])
            .status()
            .expect("kill runs");
        assert!(status.success(), "kill -{signal}");
    }

    fn wait_gone(&mut self, what: &str) {
        let deadline = Instant::now() + STEP;
        while Instant::now() < deadline {
            if !alive(self.pid()) {
                self.pid = None;
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("{what}: the server still runs");
    }

    fn gui(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(support::gui());
        match self.sway {
            Some(sway) => sway.client(self.private, &mut cmd),
            None => {
                self.private.isolate(&mut cmd);
                cmd.env_remove("WAYLAND_DISPLAY").env_remove("DISPLAY");
            }
        }
        cmd.args(args)
            .current_dir(self.private.project())
            .env("FONTCONFIG_FILE", support::fonts_conf())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd
    }

    fn presents(&self) -> usize {
        let lines: Vec<String> = fs::read_to_string(&self.probe)
            .map(|text| text.lines().map(str::to_owned).collect())
            .unwrap_or_default();
        frames(&lines)
    }
}

impl Drop for Server<'_> {
    fn drop(&mut self) {
        if let Some(pid) = self.pid.filter(|pid| alive(*pid) && self.private.owns(*pid)) {
            let _ = Command::new("kill").args(["-KILL", &pid.to_string()]).status();
        }
    }
}

/// Zombies count as dead.
fn alive(pid: u32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rsplit(')')
            .next()
            .is_some_and(|rest| !rest.trim_start().starts_with('Z'))
    })
}

fn manifests(state: &Path) -> Vec<String> {
    support::recovery_sessions(state)
        .iter()
        .map(|session| support::read_text(&session.join("MANIFEST")))
        .collect()
}

const CLOSED: &str = r#"return ned.buffer.get("first.txt") == nil"#;

const RECOVERED_TEXT: &str = r#"
    local b, m = ned.buffer.get("notes.txt"), ned.buffer.get("Messages"):text()
    local restarted = m:find(ned.opt.frame.title .. " restarted, recovered 1 unsaved buffer%(s%)")
    return restarted and b and b.modified and b:text() or false
"#;

#[test]
fn a_server_check_kills_only_an_editor_it_started() {
    if !alive(std::process::id()) {
        eprintln!("a_server_check_kills_only_an_editor_it_started: skipped: no /proc to tell a process runs");
        return;
    }
    let private = Private::new("srv-own").expect("a private directory");
    let sleep = ned_platform::test_tools::posix_tool("sleep");
    // Without the private environment, this process stands in for the user's editor.
    let mut users = Started(Command::new(&sleep).arg("30").spawn().expect("sleep runs"));
    let mut own = Command::new(&sleep);
    private.isolate(&mut own);
    let mut own = Started(own.arg("30").spawn().expect("sleep runs"));
    assert!(private.owns(own.0.id()), "a process of the check's own");
    assert!(!private.owns(users.0.id()), "a process the check did not start");

    let mut server = Server::new(&private, None);
    server.pid = Some(users.0.id());
    drop(server);
    assert!(
        users.wait(Duration::from_millis(500)).is_none(),
        "the check left the editor it did not start running"
    );

    let mut server = Server::new(&private, None);
    server.pid = Some(own.0.id());
    drop(server);
    assert!(own.wait(STEP).is_some(), "the check ended its own editor");
}

#[test]
#[ignore = "server check: run by `cargo xtask window-smoke server-without-display`"]
fn smoke_server_without_display() {
    let private = Private::new("srv-nodisplay").expect("a private directory");
    private
        .without_exit_confirmation()
        .expect("settings.toml is written");
    let notes = private.file("notes.txt", "saved\n").expect("a file");
    let mut server = Server::new(&private, None);
    server.start_daemon();
    let info = server.until_info("the UI reports its missing display", |info| {
        info["no_display"].is_string()
    });
    assert_eq!(info["daemon"], Value::Bool(true), "{info}");
    assert_eq!(info["persistent"], Value::Bool(true), "{info}");
    assert_eq!(info["frames"], 0, "a daemon starts without a frame: {info}");
    for dir in [private.state(), private.cache()] {
        let mode = ned_platform::test_tools::mode(&dir).expect("the start made it");
        assert!(
            mode.is_none_or(|mode| mode == 0o700),
            "{}: {mode:?}",
            dir.display()
        );
    }

    let refused = server.ned(&["-c", "notes.txt"]);
    assert!(!refused.status.success(), "no window without a display");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("no display"),
        "the client says why: {}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert_eq!(
        server.eval(r#"return ned.buffer.get("notes.txt") == nil"#),
        Value::Bool(true)
    );

    assert!(server.ned(&["notes.txt"]).status.success());
    assert_eq!(
        server.eval(r#"return ned.buffer.get("notes.txt") ~= nil"#),
        Value::Bool(true)
    );

    let open_notes = serde_json::json!({"path": notes, "wait": true}).to_string();
    let opened = server.call("file.open", &open_notes);
    assert!(
        opened["buffer"].is_u64(),
        "the file opens in the parked frame: {opened}"
    );
    let modified =
        server.eval(r#"local b = ned.buffer.get("notes.txt"); b:insert("unsaved "); return b.modified"#);
    assert_eq!(modified, Value::Bool(true));

    // A detached server has no controlling terminal to hang up.
    server.signal("HUP");
    thread::sleep(Duration::from_millis(300));
    assert!(alive(server.pid()), "SIGHUP leaves a detached server running");

    let mut second = server.gui(&["--fg-daemon"]);
    let empty = support::output_within(&mut second, STEP).expect("a second daemon ends");
    assert!(empty.status.success());
    let files = support::output_within(second.args(["+2", "notes.txt"]), STEP).expect("a second daemon ends");
    assert_eq!(files.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&files.stderr).contains("cannot open files"));
    assert!(alive(server.pid()), "the first server runs on");

    server.signal("TERM");
    server.wait_gone("SIGTERM ends the server");
    let written = manifests(&private.state());
    assert_eq!(written.len(), 1, "one recovery session: {written:?}");
    assert!(written[0].contains("notes.txt"), "{}", written[0]);
    assert_eq!(
        fs::read_to_string(&notes).expect("the file"),
        "saved\n",
        "nothing was saved"
    );

    fs::create_dir_all(private.project().join("launch")).expect("a folder");
    let launch = private.file("launch/first.txt", "first\n").expect("a file");
    server.start_daemon_on("launch/first.txt");
    let deadline = Instant::now() + STEP;
    loop {
        let messages = server.eval(r#"return ned.buffer.get("Messages"):text()"#);
        if messages.as_str().is_some_and(|m| m.contains("1 recovery copy")) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the next start says a copy waits: {messages}"
        );
        thread::sleep(Duration::from_millis(50));
    }
    let other = private.file("other.txt", "kept as it is\n").expect("a file");
    let shown = server.call(
        "file.open",
        &serde_json::json!({"path": other, "wait": true}).to_string(),
    );
    assert!(shown["buffer"].is_u64(), "{shown}");
    server.eval(r#"ned.window.current():split("right")"#);
    let reopened = server.call("file.open", &open_notes);
    assert!(reopened["buffer"].is_u64(), "{reopened}");
    server.eval(r#"ned.buffer.get("notes.txt"):insert("again ")"#);
    let layout = server.eval("return #ned.window.list()");
    assert_eq!(layout, Value::from(2), "two windows");
    let pid = server.pid();
    private.file("during.txt", "during restart\n").expect("a file");
    // Restart must not recreate the closed file's directory.
    let kill = server
        .eval(r#"local b = ned.buffer.get("first.txt") ned.spawn(function() b:kill() end) return b ~= nil"#);
    assert_eq!(kill, Value::Bool(true), "the server opened its file");
    let deadline = Instant::now() + STEP;
    while server.eval(CLOSED) != Value::Bool(true) {
        assert!(Instant::now() < deadline, "first.txt is killed");
        thread::sleep(Duration::from_millis(50));
    }
    let folder = launch.parent().expect("launch").to_path_buf();
    fs::remove_dir_all(&folder).expect("the folder goes");
    let mut piped = server.client(&["-", "--title", "log"]);
    piped.stdin(fs::File::open(&notes).expect("standard input"));
    let out = support::output_within(&mut piped, STEP).expect("ned -");
    assert!(out.status.success(), "piping to the server: {out:?}");
    assert_eq!(
        server.eval(r#"return ned.buffer.create { name = "initial", text = "new" }.modified"#),
        Value::Bool(false)
    );
    assert_eq!(
        server.eval(r#"local b = ned.buffer.get("scratch") b:insert("headless notes") return b:text()"#),
        "headless notes"
    );
    let _ = server.ned(&["call", "command.run", r#"{"name": "server.restart"}"#]);
    let during = server.ned(&["during.txt"]);
    assert!(during.status.success(), "file during restart: {during:?}");
    let deadline = Instant::now() + STEP;
    loop {
        // The restart summary in `Messages` distinguishes restored text from the original unsaved text.
        let back = server.eval(RECOVERED_TEXT);
        if back.as_str().is_some_and(|text| text.contains("again")) {
            break;
        }
        assert!(Instant::now() < deadline, "the unsaved text came back: {back}");
        thread::sleep(Duration::from_millis(50));
    }
    assert!(alive(pid), "a restart keeps the process");
    assert_eq!(server.call("server.info", "{}")["pid"], pid);
    assert_eq!(
        server.eval(r#"return ned.buffer.get("during.txt") ~= nil"#),
        Value::Bool(true)
    );
    while server.eval(r#"return ned.buffer.get("other.txt"):text()"#) != "kept as it is\n" {
        assert!(Instant::now() < deadline, "the parked file loads after recovery");
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(server.eval(r#"return ned.buffer.get("log"):text()"#), "saved\n");
    assert_eq!(server.eval(r#"return ned.buffer.get("initial"):text()"#), "new");
    assert_eq!(
        server.eval(r#"return ned.buffer.get("initial").modified or ned.buffer.get("log").modified"#),
        Value::Bool(false)
    );
    assert_eq!(
        server.eval(r#"return ned.buffer.get("scratch"):text()"#),
        "headless notes"
    );
    assert_eq!(
        server.eval(CLOSED),
        Value::Bool(true),
        "a closed file of the command line stays closed"
    );
    assert!(!folder.exists(), "and its folder is not made again");
    assert_eq!(
        server.eval("return #ned.window.list()"),
        layout,
        "and its windows"
    );
    assert_eq!(
        fs::read_to_string(&notes).expect("the file"),
        "saved\n",
        "nothing was saved"
    );
    assert_eq!(
        support::recovered(&private),
        ["again saved\n", "unsaved saved\n"],
        "both the restored draft and the earlier SIGTERM copy survive a restart"
    );

    server.eval(r#"ned.spawn(function() ned.command.run("file.new") end)"#);
    let drafted =
        server.eval(r#"local b = ned.buffer.get("Untitled"); b:insert("a draft"); return b.modified"#);
    assert_eq!(drafted, Value::Bool(true));
    let ended = server.call("server.exit", "{}");
    assert_eq!(
        ended["status"], "ending",
        "without a frame the server asks nobody: {ended}"
    );
    server.wait_gone("server.exit ends the server");
    let kept = manifests(&private.state());
    assert_eq!(kept.len(), 2, "SIGTERM's copies and the exit's: {kept:?}");
    assert_eq!(
        support::recovered(&private),
        ["a draft", "again saved\n", "unsaved saved\n"],
        "the new exit copies replace only the restored draft"
    );
    assert!(
        kept.iter()
            .any(|rows| rows.contains("\tnotes.txt\t") && rows.contains("\tUntitled\t-\t")),
        "{kept:?}"
    );
}

#[test]
#[ignore = "window check: needs sway; run by `cargo xtask window-smoke server-start`"]
fn smoke_server_start() {
    if let Some(tool) = missing_tool() {
        eprintln!("smoke_server_start: skipped: `{tool}` is not installed");
        return;
    }
    let private = Private::new("srv-start").expect("a private directory");
    private
        .without_exit_confirmation()
        .expect("settings.toml is written");
    private.file("notes.txt", "saved\n").expect("a file");
    private.file("other.txt", "other\n").expect("a file");
    private.file("third.txt", "third\n").expect("a file");
    let sway = Sway::start(&private).expect("a private sway");
    let mut server = Server::new(&private, Some(&sway));

    let started = server.ned(&["+1:3", "notes.txt"]);
    assert!(
        started.status.success(),
        "ned +LINE:COL FILE starts a server: {}",
        String::from_utf8_lossy(&started.stderr)
    );
    let info = server.until_info("the started server shows a window", |info| info["frames"] == 1);
    server.remember(&info);
    assert_eq!(
        info["daemon"],
        Value::Bool(false),
        "the thin client starts no daemon: {info}"
    );
    let cmdline = fs::read(format!("/proc/{}/cmdline", server.pid())).expect("its command line");
    assert!(
        !String::from_utf8_lossy(&cmdline).contains("--fg-daemon"),
        "{}",
        String::from_utf8_lossy(&cmdline)
    );
    assert_eq!(
        server.eval("return ned.buffer.current().name"),
        Value::from("notes.txt"),
        "its window shows the file"
    );
    assert_eq!(
        server.eval("return ned.view.current():selections()[1].head"),
        Value::from(2),
        "point is where +1:3 put it: the started ned-editor got the position"
    );

    let second = server.ned(&["-c", "other.txt"]);
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    server.until_info("ned -c opens a second window of the same server", |info| {
        info["frames"] == 2
    });

    let before = server.frame_buffers();
    let joined = Started(server.gui(&["third.txt"]).spawn().expect("ned-editor runs")).wait(STEP);
    assert!(
        joined.is_some_and(|status| status.success()),
        "ned-editor hands its file over and ends: {joined:?}"
    );
    let info = server.until_info("ned-editor opens a third window of the same server", |info| {
        info["frames"] == 3
    });
    assert_eq!(
        info["pid"].as_u64(),
        Some(u64::from(server.pid())),
        "the same server: {info}"
    );
    // Mapping and focus are asynchronous. Check the window the client actually opened.
    let opened = server.frame_buffers();
    assert!(
        before.iter().all(|(id, file)| opened.get(id) == Some(file)),
        "the original windows kept their files: {opened:?}"
    );
    let (_, file) = opened
        .iter()
        .find(|(id, _)| !before.contains_key(id))
        .expect("a new window");
    assert_eq!(file, "third.txt", "its new window shows the file");

    // Simulate two simultaneous `ned FILE` launches. The detached editor reuses the open window.
    private.file("fourth.txt", "fourth\n").expect("a file");
    let beside = Started(
        server
            .gui(&["fourth.txt"])
            .env(autostart::DETACHED_ENV, "1")
            .spawn()
            .expect("ned-editor runs"),
    )
    .wait(STEP);
    assert!(
        beside.is_some_and(|status| status.success()),
        "the started ned-editor hands its file over: {beside:?}"
    );
    let reused = server.frame_buffers();
    assert!(reused.keys().eq(opened.keys()), "same windows: {reused:?}");
    assert!(
        reused.values().any(|file| file == "fourth.txt"),
        "an existing window shows the file: {reused:?}"
    );
    let info = server.until_info("the server answers", |info| info["frames"].is_u64());
    assert_eq!(info["frames"], 3, "no window more: {info}");

    let ended = server.call("server.exit", "{}");
    assert_eq!(ended["status"], "asking", "{ended}");
    server.wait_gone("server.exit ends the server");

    // Both clients can see an absent primary. Neither may succeed until its files reach that editor.
    for name in ["first.txt", "second.txt", "third-file.txt"] {
        private.file(name, name).expect("a file");
    }
    let mut first = Started(server.client(&["first.txt"]).spawn().expect("first client"));
    let mut second = Started(
        server
            .client(&["second.txt", "third-file.txt"])
            .spawn()
            .expect("second client"),
    );
    assert!(first.wait(STEP).is_some_and(|status| status.success()));
    assert!(second.wait(STEP).is_some_and(|status| status.success()));
    let info = server.until_info("one editor answers", |info| info["pid"].is_u64());
    server.remember(&info);
    assert_eq!(info["frames"], 1);
    assert!(secondaries(&private).is_empty());
    for name in ["first.txt", "second.txt", "third-file.txt"] {
        assert_eq!(
            server.eval(&format!("return ned.buffer.get({name:?}) ~= nil")),
            Value::Bool(true),
            "{name}"
        );
    }
    assert_eq!(server.call("server.exit", "{}")["status"], "asking");
    server.wait_gone("the single server exits");

    terminal_start(&private, &sway);
}

fn terminal_start(private: &Private, sway: &Sway) {
    let mut server = Server::new(private, Some(sway));
    for persistent in [false, true] {
        if persistent {
            private
                .init_lua("ned.opt.server.persistent = true\n")
                .expect("init.lua is written");
        }
        let out = server.ned(&["-c", "--terminal", "--", "sh", "-c", "exit 0"]);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let info = server.call("server.info", "{}");
        server.remember(&info);
        assert_eq!(info["daemon"], Value::Bool(false), "{info}");
        assert_eq!(info["persistent"], Value::Bool(persistent), "{info}");
        assert_eq!(info["frames"], 1, "{info}");
        // Wait for the command to finish so closing the window needs no answer.
        until("the terminal is ready to close", || {
            sway.focused(private).expect("sway's tree").is_some()
                && server.eval("return ned.terminal.of(ned.buffer.current()):state()") == "exited"
        });
        sway.close_focused(private).expect("the terminal window closes");
        if persistent {
            server.until_info("closing the terminal parks its frame", |info| {
                info["frames"] == 0 && info["parked"] == Value::Bool(true)
            });
            assert_eq!(server.call("server.exit", "{}")["status"], "ending");
        }
        server.wait_gone("the terminal's server exits");
    }
}

struct Started(Child);

impl Started {
    fn wait(&mut self, limit: Duration) -> Option<ExitStatus> {
        support::wait_until(&mut self.0, limit)
            .unwrap_or_else(|err| panic!("process {} cannot be waited for: {err}", self.0.id()))
    }
}

impl Drop for Started {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

fn socket_dir(private: &Private) -> PathBuf {
    instance::socket_dir(&private.run().join(private.app()), private.app())
}

fn secondaries(private: &Private) -> Vec<String> {
    fs::read_dir(socket_dir(private))
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| {
                    name.starts_with(&format!("{}-", instance::PRIMARY)) && name.ends_with(".sock")
                })
                .collect()
        })
        .unwrap_or_default()
}

fn until_secondary(private: &Private, started: &mut Started, what: &str) -> String {
    let own = format!("{}-{}.sock", instance::PRIMARY, started.0.id());
    let deadline = Instant::now() + STEP;
    while !secondaries(private).contains(&own) {
        assert!(
            started.wait(Duration::ZERO).is_none(),
            "{what} runs an editor of its own"
        );
        assert!(Instant::now() < deadline, "{what} listens on {own}");
        thread::sleep(Duration::from_millis(50));
    }
    own
}

#[test]
#[ignore = "window check: needs sway; run by `cargo xtask window-smoke server-handoff`"]
fn smoke_server_handoff() {
    if let Some(tool) = missing_tool() {
        eprintln!("smoke_server_handoff: skipped: `{tool}` is not installed");
        return;
    }
    let private = Private::new("srv-handoff").expect("a private directory");
    private
        .without_exit_confirmation()
        .expect("settings.toml is written");
    // Even with persistence enabled, a secondary must exit with its window.
    fs::OpenOptions::new()
        .append(true)
        .open(private.config().join("settings.toml"))
        .and_then(|mut settings| settings.write_all(b"[server]\npersistent = true\n"))
        .expect("settings.toml is written");
    private.file("notes.txt", "saved\n").expect("a file");
    private.file("other.txt", "other\n").expect("a file");
    let sway = Sway::start(&private).expect("a private sway");
    let mut server = Server::new(&private, Some(&sway));

    let first = Started(server.gui(&["notes.txt"]).spawn().expect("ned-editor starts"));
    server.pid = Some(first.0.id());
    server.until_info("ned-editor opens its window", |info| info["frames"] == 1);

    let log = private.root().join("second-ned-editor.log");
    let mut second = server.gui(&["other.txt"]);
    second.stderr(fs::File::create(&log).expect("the log is created"));
    let mut second = Started(second.spawn().expect("a second ned-editor starts"));
    let status = second.wait(STEP);
    let said = fs::read_to_string(&log).unwrap_or_default();
    assert!(
        status.is_some_and(|status| status.success()),
        "a second ned-editor hands its window to the running one and exits 0 ({status:?}): {said}"
    );
    let info = server.until_info("the running ned opens a second window", |info| {
        info["frames"] == 2
    });
    assert_eq!(
        info["pid"].as_u64(),
        Some(u64::from(server.pid())),
        "the window is the first ned's: {info}"
    );
    assert_eq!(
        secondaries(&private),
        Vec::<String>::new(),
        "no second editor runs"
    );
    let frames = server.frame_buffers();
    assert_eq!(
        frames.values().map(String::as_str).collect::<Vec<_>>(),
        ["notes.txt", "other.txt"],
        "the new window visits the file: {frames:?}"
    );

    let mut bare = Started(server.gui(&["-Q"]).spawn().expect("ned-editor -Q starts"));
    until_secondary(&private, &mut bare, "ned-editor -Q");
    drop(bare);

    let ended = server.call("server.exit", "{}");
    assert_eq!(ended["status"], "asking", "{ended}");
    server.wait_gone("server.exit ends the server");
    drop(first);

    // A bare editor must leave the primary socket available.
    let mut bare = Started(server.gui(&["-Q"]).spawn().expect("ned-editor -Q starts"));
    until_secondary(&private, &mut bare, "ned-editor -Q with no ned running");
    let user = Started(server.gui(&["other.txt"]).spawn().expect("ned-editor starts"));
    server.pid = Some(user.0.id());
    let info = server.until_info("the ned-editor after ned-editor -Q answers", |info| {
        info["frames"] == 1
    });
    assert_eq!(
        info["pid"].as_u64(),
        Some(u64::from(server.pid())),
        "the ned-editor after ned-editor -Q is the user's ned: {info}"
    );
    let ended = server.call("server.exit", "{}");
    assert_eq!(ended["status"], "asking", "{ended}");
    server.wait_gone("server.exit ends the user's ned");
    drop((user, bare));
    until("the previous windows have closed", || {
        sway.app_ids(&private).expect("sway's tree").is_empty()
    });

    // Hold the primary lock to simulate losing a startup race to another editor.
    let held = instance::claim(&socket_dir(&private), std::process::id()).expect("the primary lock");
    assert!(held.is_primary(), "no ned holds the primary lock");
    let mut lost = Started(server.gui(&["notes.txt"]).spawn().expect("ned-editor starts"));
    let own = until_secondary(&private, &mut lost, "a ned-editor that lost the primary socket");
    let socket = socket_dir(&private).join(own);
    let socket = socket.to_str().expect("a socket path in UTF-8");
    let deadline = Instant::now() + STEP;
    loop {
        let out = server.ned(&["--socket", socket, "call", "server.info", "{}"]);
        let info: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
        if info["frames"] == 1 && info["persistent"] == Value::Bool(false) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the secondary shows its window and is not persistent: {info}"
        );
        thread::sleep(Duration::from_millis(50));
    }
    until("sway has focused the secondary window", || {
        sway.focused(&private).expect("sway's tree").is_some()
    });
    sway.close_focused(&private).expect("the window closes");
    let status = lost.wait(STEP);
    assert!(
        status.is_some_and(|status| status.success()),
        "closing its window ends the secondary ({status:?})"
    );
    drop(held);
}

#[test]
#[ignore = "window check: needs sway; run by `cargo xtask window-smoke server`"]
fn smoke_server() {
    if let Some(tool) = missing_tool() {
        eprintln!("smoke_server: skipped: `{tool}` is not installed");
        return;
    }
    let private = Private::new("srv").expect("a private directory");
    private
        .without_exit_confirmation()
        .expect("settings.toml is written");
    private.file("notes.txt", "saved\n").expect("a file");
    let sway = Sway::start(&private).expect("a private sway");
    let mut keyboard = Keyboard::start(&sway, &private).expect("the virtual keyboard registers");
    let mut server = Server::new(&private, Some(&sway));
    server.start_daemon();
    let info = server.until_info("the daemon counts its frames", |info| info["frames"].is_u64());
    assert_eq!(info["frames"], 0, "ned --daemon opens no frame: {info}");
    assert_eq!(server.presents(), 0, "ned --daemon opens no window");

    let opened = server.ned(&["-c", "notes.txt"]);
    assert!(
        opened.status.success(),
        "{}",
        String::from_utf8_lossy(&opened.stderr)
    );
    let deadline = Instant::now() + STEP;
    while server.presents() == 0 {
        assert!(Instant::now() < deadline, "ned -c FILE opens a window");
        thread::sleep(Duration::from_millis(20));
    }
    let shell = server.eval(
        r#"local t = ned.terminal.open { cmd = { "sh" }, placement = "hidden" }; return t:buffer().name"#,
    );
    assert!(shell.is_string(), "a terminal runs a shell: {shell}");
    server.eval(r#"ned.window.current():split("right")"#);
    let layout = server.eval("return #ned.window.list()");
    server.eval(r#"ned.clipboard.write("copied in the server")"#);

    sway.close_focused(&private).expect("the window closes");
    let info = server.until_info("closing the window parks its frame", |info| {
        info["frames"] == 0 && info["parked"] == Value::Bool(true)
    });
    assert!(alive(server.pid()), "the server runs on: {info}");
    let running = server.eval(&format!(
        r#"return ned.terminal.of(ned.buffer.get({shell})):state() ~= "exited""#
    ));
    assert_eq!(running, Value::Bool(true), "the terminal's shell runs on");

    let back = server.ned(&["notes.txt"]);
    assert!(back.status.success(), "{}", String::from_utf8_lossy(&back.stderr));
    server.until_info("ned FILE brings a window back", |info| info["frames"] == 1);
    assert_eq!(
        server.eval("return #ned.window.list()"),
        layout,
        "the same layout"
    );

    let ended = server.call("server.exit", "{}");
    assert_eq!(ended["status"], "asking", "{ended}");
    let deadline = Instant::now() + STEP;
    let asked = r#"local b = ned.buffer.get("Minibuf-1")
                   return b ~= nil and b:text():find("kill and exit?", 1, true) ~= nil"#;
    while server.eval(asked) != Value::Bool(true) {
        assert!(
            Instant::now() < deadline,
            "server.exit asks about the running shell"
        );
        thread::sleep(Duration::from_millis(20));
    }
    // The window that came back may take the keyboard's focus a moment later than the question shows.
    let deadline = Instant::now() + STEP;
    while alive(server.pid()) {
        assert!(
            Instant::now() < deadline,
            "server.exit ends the server once answered"
        );
        keyboard.keys("y").expect("the answer is typed");
        let answered = Instant::now() + Duration::from_secs(2);
        while alive(server.pid()) && Instant::now() < answered {
            thread::sleep(Duration::from_millis(20));
        }
    }
    server.wait_gone("server.exit ends the server");
    let mut paste = Command::new("wl-paste");
    sway.client(&private, &mut paste);
    let pasted = paste.arg("--no-newline").output().expect("wl-paste runs");
    assert_eq!(
        String::from_utf8_lossy(&pasted.stdout),
        "copied in the server",
        "the copy outlives the server"
    );

    restart_with_a_drop_down(&private, &sway);

    if std::env::var_os("NED_SMOKE_SYSTEMD").is_some() {
        transient_unit(&private, &sway);
    } else {
        eprintln!("smoke_server: the transient unit's stop is skipped (NED_SMOKE_SYSTEMD=1 runs it)");
    }
}

fn frame_classes(server: &Server) -> Value {
    server.eval(
        r#"local out = {}
           for _, f in ipairs(ned.frame.list()) do
             out[#out + 1] = ned.option.get("frame.class", { frame = f }) .. " "
               .. ned.option.get("frame.opacity", { frame = f })
           end
           table.sort(out)
           return table.concat(out, ", ")"#,
    )
}

fn restart_with_a_drop_down(private: &Private, sway: &Sway) {
    let mut server = Server::new(private, Some(sway));
    let quake = server.ned(&[
        "-c",
        "--class",
        "com.test.quake",
        "--set",
        "frame.opacity=70",
        "--terminal",
        "--",
        "sh",
    ]);
    assert!(
        quake.status.success(),
        "{}",
        String::from_utf8_lossy(&quake.stderr)
    );
    let info = server.until_info("the drop-down's ned -c starts a server", |info| {
        info["frames"] == 1
    });
    server.remember(&info);
    let main = server.ned(&["-c", "notes.txt"]);
    assert!(main.status.success(), "{}", String::from_utf8_lossy(&main.stderr));
    server.until_info("ned -c FILE opens the main window", |info| info["frames"] == 2);
    let windows = |what: &str| {
        let deadline = Instant::now() + STEP;
        loop {
            let mut ids = sway.app_ids(private).expect("sway's tree");
            ids.sort();
            if ids.len() == 2 && ids.iter().any(|id| id == "com.test.quake") {
                return ids;
            }
            assert!(Instant::now() < deadline, "{what}: sway shows {ids:?}");
            thread::sleep(Duration::from_millis(50));
        }
    };
    let before = windows("two windows");
    sway.focus(private, "com.test.quake")
        .expect("the drop-down takes the focus");
    until("the core hears of the drop-down's focus", || {
        focused_class(&server) == "com.test.quake"
    });
    let classes = frame_classes(&server);
    assert!(
        classes.as_str().is_some_and(|c| c.contains("com.test.quake 70")),
        "{classes}"
    );

    let pid = server.pid();
    let _ = server.ned(&["call", "command.run", r#"{"name": "server.restart"}"#]);
    let deadline = Instant::now() + STEP;
    while server.eval(
        r#"return ned.buffer.get("Messages"):text():find(ned.opt.frame.title .. " restarted", 1, true) ~= nil"#,
    )
        != Value::Bool(true)
    {
        assert!(Instant::now() < deadline, "the server restarts");
        thread::sleep(Duration::from_millis(50));
    }
    assert!(alive(pid), "a restart keeps the process");
    let info = server.until_info("the restart opens both windows again", |info| info["frames"] == 2);
    assert_eq!(info["daemon"], Value::Bool(false), "{info}");
    assert_eq!(info["persistent"], Value::Bool(false), "{info}");
    assert_eq!(info["parked"], Value::Bool(false), "{info}");
    assert_eq!(windows("both windows again"), before, "of the same classes");
    assert_eq!(frame_classes(&server), classes, "the drop-down's opacity too");
    // Sway may focus either window because mapping depends on the first draw,
    // which includes GPU startup for the first window.
    until("the core's focus is the window sway focused", || {
        let shown = sway.focused(private).expect("sway's tree");
        shown.is_some_and(|id| focused_class(&server) == id)
    });
}

fn focused_class(server: &Server) -> Value {
    server.eval(r#"return ned.option.get("frame.class", { frame = ned.frame.current() })"#)
}

fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + STEP;
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        thread::sleep(Duration::from_millis(50));
    }
}

fn stop_unit(unit: &str) -> ExitStatus {
    Command::new("systemctl")
        .args(["--user", "stop", unit])
        .status()
        .expect("systemctl runs")
}

struct UnitStopped(Option<String>);

impl Drop for UnitStopped {
    fn drop(&mut self) {
        if let Some(unit) = self.0.take() {
            let _ = Command::new("systemctl").args(["--user", "stop", &unit]).status();
        }
    }
}

/// The clipboard keeper needs its own scope to survive the unit stopping.
fn transient_unit(private: &Private, sway: &Sway) {
    let unit = format!("{}-unit", private.app());
    let mut env = Command::new("true");
    sway.client(private, &mut env);
    let mut start = Command::new("systemd-run");
    start.args(["--user", "--unit", &unit, "--collect", "--quiet"]);
    for (name, value) in env.get_envs() {
        if let Some(value) = value {
            start.arg(format!(
                "--setenv={}={}",
                name.to_string_lossy(),
                value.to_string_lossy()
            ));
        }
    }
    start.arg(support::gui()).arg("--fg-daemon");
    assert!(
        start.status().expect("systemd-run runs").success(),
        "the unit starts"
    );
    let mut running = UnitStopped(Some(unit.clone()));
    let server = Server::new(private, Some(sway));
    server.until_info("the unit's server answers", |info| info["pid"].is_u64());
    server.eval(r#"ned.clipboard.write("copied in the unit")"#);
    running.0 = None;
    let stopped = stop_unit(&unit);
    assert!(stopped.success(), "the unit stops");
    let mut paste = Command::new("wl-paste");
    sway.client(private, &mut paste);
    let pasted = paste.arg("--no-newline").output().expect("wl-paste runs");
    assert_eq!(String::from_utf8_lossy(&pasted.stdout), "copied in the unit");
}
