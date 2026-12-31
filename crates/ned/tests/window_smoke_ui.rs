// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Window checks run under a private sway. Register the virtual keyboard before opening a window
//! so smithay-clipboard has a seat before focus. On macOS, `window_smoke_main.rs` runs the UI
//! on the main thread on the system display.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod support;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use ned_platform::test_tools;

use support::{Gui, Keyboard, Private, Sway, frames, has, shots_dir, tools_present};

pub(crate) const ROLE: &str = "NED_SMOKE_ROLE";

const SAID: &str = "@@ ";

const ANSWER: Duration = Duration::from_secs(10);

/// A helper process: this test binary running the check's own test function in a role.
struct Helper {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    what: &'static str,
}

impl Helper {
    fn start(sway: &Sway, private: &Private, function: &str, role: &str, what: &'static str) -> Helper {
        Helper::start_logged(sway, private, function, role, what, None)
    }

    fn start_logged(
        sway: &Sway,
        private: &Private,
        function: &str,
        role: &str,
        what: &'static str,
        wayland_log: Option<&Path>,
    ) -> Helper {
        let mut cmd = Command::new(std::env::current_exe().expect("the test binary"));
        sway.client(private, &mut cmd);
        let stderr = match wayland_log {
            Some(log) => {
                cmd.env("WAYLAND_DEBUG", "client");
                Stdio::from(fs::File::create(log).expect("the Wayland log"))
            }
            None => Stdio::inherit(),
        };
        Helper::spawn(cmd, function, role, what, stderr)
    }

    #[allow(dead_code, reason = "window_smoke_main.rs's check starts it")]
    fn start_without_compositor(private: &Private, function: &str, role: &str, what: &'static str) -> Helper {
        let mut cmd = Command::new(std::env::current_exe().expect("the test binary"));
        private.isolate(&mut cmd);
        Helper::spawn(cmd, function, role, what, Stdio::inherit())
    }

    fn spawn(mut cmd: Command, function: &str, role: &str, what: &'static str, stderr: Stdio) -> Helper {
        let mut child = cmd
            .args([
                function,
                "--exact",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(ROLE, role)
            .env("FONTCONFIG_FILE", support::fonts_conf())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()
            .expect("the helper starts");
        let stdin = child.stdin.take().expect("its stdin");
        let stdout = BufReader::new(child.stdout.take().expect("its stdout"));
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                // libtest's `test smoke_x ... ` may start the helper's first line.
                if let Some(at) = line.find(SAID) {
                    let _ = tx.send(line[at + SAID.len()..].to_owned());
                }
            }
        });
        Helper {
            child,
            stdin,
            lines,
            what,
        }
    }

    fn say(&mut self, line: &str) {
        writeln!(self.stdin, "{line}").expect("the helper listens");
        self.stdin.flush().expect("the helper listens");
    }

    fn expect(&mut self, wanted: impl Fn(&str) -> bool, why: &str) -> String {
        let deadline = Instant::now() + ANSWER;
        let mut seen = Vec::new();
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            match self.lines.recv_timeout(left) {
                Ok(line) if wanted(&line) => return line,
                Ok(line) => seen.push(line),
                Err(_) => break,
            }
        }
        panic!("{}: no line for {why}; it said {seen:?}", self.what);
    }

    fn expect_prefix(&mut self, prefix: &str) -> String {
        self.expect(|l| l.starts_with(prefix), prefix)
    }

    fn next(&mut self, why: &str) -> String {
        self.lines
            .recv_timeout(ANSWER)
            .unwrap_or_else(|_| panic!("{}: no line for {why}", self.what))
    }

    fn finish(mut self) {
        self.say("quit");
        let deadline = Instant::now() + ANSWER;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.child.try_wait() {
                assert!(status.success(), "{} ended badly: {status}", self.what);
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("{} did not end", self.what);
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

fn wayland_tool(sway: &Sway, private: &Private, tool: &str, args: &[&str]) -> String {
    let mut cmd = Command::new(tool);
    sway.client(private, &mut cmd);
    let out = cmd
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .expect("the tool runs");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// `wl-copy` returns while a background process keeps serving the selection.
fn wl_copy(sway: &Sway, private: &Private, primary: bool, text: &str) {
    let mut cmd = Command::new("wl-copy");
    sway.client(private, &mut cmd);
    if primary {
        cmd.arg("--primary");
    }
    let status = cmd
        .arg(text)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("wl-copy runs");
    assert!(status.success(), "wl-copy: {status}");
}

fn wl_paste_until(sway: &Sway, private: &Private, primary: bool, wanted: &str) -> String {
    let mut args = vec!["--no-newline"];
    if primary {
        args.push("--primary");
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let pasted = wayland_tool(sway, private, "wl-paste", &args);
        if pasted == wanted || Instant::now() >= deadline {
            return pasted;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn host_session(check: &str) -> (Private, Sway, Keyboard, Helper) {
    host_session_logged(check, None)
}

fn host_session_logged(check: &str, wayland_log: Option<&str>) -> (Private, Sway, Keyboard, Helper) {
    let (private, sway, keyboard, mut host) = host_unshown(check, wayland_log);
    host.expect(|l| l == "focus true", "the window's focus");
    (private, sway, keyboard, host)
}

/// Wayland shows and focuses the window only with its first frame.
fn host_unshown(check: &str, wayland_log: Option<&str>) -> (Private, Sway, Keyboard, Helper) {
    let private = Private::new(check).expect("a private directory");
    private.with_area_keys().expect("settings.toml is written");
    let sway = Sway::start(&private).expect("a private sway");
    let keyboard = Keyboard::start(&sway, &private).expect("the virtual keyboard registers");
    let log = wayland_log.map(|name| private.root().join(name));
    let mut host = Helper::start_logged(
        &sway,
        &private,
        &format!("smoke_{check}"),
        "host",
        "the UI host",
        log.as_deref(),
    );
    host.expect_prefix("ready");
    (private, sway, keyboard, host)
}

#[test]
#[ignore = "needs sway, wl-clipboard and xkbcli; run by `cargo xtask window-smoke clipboard`"]
fn smoke_clipboard() {
    if std::env::var_os(ROLE).is_some() {
        return host::run(host::Check::Clipboard);
    }
    if !tools_present(&["wl-copy", "wl-paste"]) {
        return;
    }
    let (private, sway, mut keyboard, mut host) = host_session_logged("clipboard", Some(WAYLAND_LOG));

    let copied = "from wl-copy ✓ 日本語";
    wl_copy(&sway, &private, false, copied);
    assert_eq!(
        wl_paste_until(&sway, &private, false, copied),
        copied,
        "wl-copy serves the clipboard"
    );
    host.say("read clipboard");
    assert_eq!(
        host.expect_prefix("read clipboard"),
        format!("read clipboard Ok({copied:?})"),
        "ned-clip reads what wl-copy put on the clipboard"
    );
    // The compositor needs a serial newer than wl-copy's. The window's focus predates it.
    keyboard.type_text("k").expect("a key is typed");
    let killed = "killed in ned → wl-paste ✓";
    host.say(&format!("write clipboard {killed}"));
    host.expect_prefix("wrote clipboard");
    assert_eq!(wl_paste_until(&sway, &private, false, killed), killed);

    let selected = "ned's region";
    keyboard.type_text("k").expect("a key is typed");
    host.say(&format!("write primary {selected}"));
    host.expect_prefix("wrote primary");
    assert_eq!(wl_paste_until(&sway, &private, true, selected), selected);
    let middle = "a middle click's text";
    wl_copy(&sway, &private, true, middle);
    assert_eq!(
        wl_paste_until(&sway, &private, true, middle),
        middle,
        "wl-copy serves the primary selection"
    );
    host.say("read primary");
    assert_eq!(
        host.expect_prefix("read primary"),
        format!("read primary Ok({middle:?})")
    );
    host.finish();
    let log = fs::read_to_string(private.root().join(WAYLAND_LOG)).expect("the host's Wayland log");
    let devices = DeviceRequests::of(&log);
    assert_eq!(devices.data, 1, "one wl_data_device for the process: {devices:?}");
    assert_eq!(devices.primary, 1, "one primary-selection device: {devices:?}");
    assert!(
        devices.data_control > 0,
        "sway offers data-control, and the reads go through it: {devices:?}"
    );
    println!("window-smoke clipboard: ok; wl-copy and wl-paste round trips on both selections; {devices:?}");
}

const KEEPER_INIT: &str = r#"
ned.command.define("smoke.copy_primary", {
  doc = "Write the primary selection.",
  run = function() ned.clipboard.write("primary kept", { selection = "primary" }) end,
})
ned.keymap.set("global", "C-c p", "smoke.copy_primary")
ned.keymap.set("global", "C-c w", "test.wedge")
"#;

#[test]
#[ignore = "needs sway, wl-clipboard and xkbcli; run by `cargo xtask window-smoke clipboard-keep`"]
fn smoke_clipboard_keep() {
    if !tools_present(&["wl-copy", "wl-paste"]) {
        return;
    }
    let private = Private::new("clipboard-keep").expect("a private directory");
    private.with_area_keys().expect("settings.toml is written");
    let sway = Sway::start(&private).expect("a private sway");
    let mut keyboard = Keyboard::start(&sway, &private).expect("the virtual keyboard registers");
    let paste = |primary: bool, wanted: &str| wl_paste_until(&sway, &private, primary, wanted);

    let mut gui = keeper_run(&sway, &private, None);
    kill_line(&mut keyboard, "kept after C-x C-c");
    keyboard.keys("C-c p").expect("C-c p is typed");
    assert_eq!(
        paste(true, "primary kept"),
        "primary kept",
        "ned serves the primary selection"
    );
    assert_eq!(
        paste(false, "kept after C-x C-c"),
        "kept after C-x C-c",
        "and its kill"
    );
    assert!(keepers(&private).is_empty(), "no keeper while ned runs");
    keyboard.keys("C-x C-c").expect("C-x C-c is typed");
    gui.wait_exit_question(Duration::from_secs(10))
        .expect("the exit prompt shows");
    keyboard.type_text("y").expect("the exit prompt is answered");
    let status = gui.wait_exit(Duration::from_secs(10)).expect("ned-editor ends");
    assert!(status.success(), "a clean exit: {status}");
    assert_eq!(
        paste(false, "kept after C-x C-c"),
        "kept after C-x C-c",
        "the kill outlives ned"
    );
    assert_eq!(
        paste(true, "primary kept"),
        "primary kept",
        "so does the primary selection"
    );
    assert_eq!(keepers(&private).len(), 1, "one keeper serves both");
    wl_copy(&sway, &private, false, "another client's copy");
    paste(false, "another client's copy");
    assert_eq!(
        keepers_settled(&private, 1),
        1,
        "it still serves the primary selection"
    );
    wl_copy(&sway, &private, true, "another client's selection");
    assert_eq!(keepers_settled(&private, 0), 0, "it ends once both are taken");

    let mut gui = keeper_run(&sway, &private, None);
    kill_line(&mut keyboard, "kept after SIGTERM");
    paste(false, "kept after SIGTERM");
    gui.signal("TERM").expect("SIGTERM is sent");
    let status = gui.wait_exit(Duration::from_secs(10)).expect("ned-editor ends");
    assert!(status.success(), "the exit sequence ran: {status}");
    assert_eq!(paste(false, "kept after SIGTERM"), "kept after SIGTERM");
    assert_eq!(keepers(&private).len(), 1);

    let mut gui = keeper_run(&sway, &private, None);
    kill_line(&mut keyboard, "replaced before the exit");
    paste(false, "replaced before the exit");
    assert_eq!(
        keepers_settled(&private, 0),
        0,
        "ned's copy replaced the keeper's"
    );
    wl_copy(&sway, &private, false, "theirs");
    paste(false, "theirs");
    gui.signal("INT").expect("SIGINT is sent");
    let status = gui.wait_exit(Duration::from_secs(10)).expect("ned-editor ends");
    assert!(status.success(), "SIGINT runs the exit sequence: {status}");
    thread::sleep(Duration::from_millis(500));
    assert!(keepers(&private).is_empty(), "ned no longer held the clipboard");
    assert_eq!(paste(false, "theirs"), "theirs");

    // A stale handoff must never overwrite another client's newer selection.
    let (answer, status) = keeper_by_hand(&sway, &private, b"clipboard held 8\nnot mine");
    assert!(answer.starts_with("error: "), "the keeper refuses: {answer:?}");
    assert_eq!(status.code(), Some(1), "and serves nothing: {status}");
    assert_eq!(paste(false, "theirs"), "theirs", "the clipboard stays theirs");

    let mut gui = keeper_run(&sway, &private, Some("always"));
    kill_line(&mut keyboard, "first copy");
    assert_eq!(paste(false, "first copy"), "first copy");
    assert_eq!(
        keepers_settled(&private, 1),
        1,
        "a keeper serves the copy while ned runs"
    );
    kill_line(&mut keyboard, "kept after SIGKILL");
    assert_eq!(paste(false, "kept after SIGKILL"), "kept after SIGKILL");
    assert_eq!(
        keepers_settled(&private, 1),
        1,
        "the newer keeper replaced the older"
    );
    gui.signal("KILL").expect("SIGKILL is sent");
    gui.wait_exit(Duration::from_secs(10)).expect("ned-editor ends");
    assert_eq!(paste(false, "kept after SIGKILL"), "kept after SIGKILL");

    let mut gui = keeper_run(&sway, &private, Some("never"));
    kill_line(&mut keyboard, "let go");
    assert_eq!(paste(false, "let go"), "let go");
    assert_eq!(
        keepers_settled(&private, 0),
        0,
        "ned's copy replaced the keeper's"
    );
    keyboard.keys("C-x C-c").expect("C-x C-c is typed");
    gui.wait_exit_question(Duration::from_secs(10))
        .expect("the exit prompt shows");
    keyboard.type_text("y").expect("the exit prompt is answered");
    let status = gui.wait_exit(Duration::from_secs(10)).expect("ned-editor ends");
    assert!(status.success(), "a clean exit: {status}");
    thread::sleep(Duration::from_millis(500));
    assert!(keepers(&private).is_empty(), "no keeper");
    assert_eq!(paste(false, ""), "", "nothing is copied");

    // Run this last. Two consecutive failed starts (counting SIGKILL) would put
    // the next run in safe mode, skipping init.lua.
    let mut gui = keeper_run(&sway, &private, None);
    // During the 5 s wedge, only a second SIGINT should force this shutdown to finish.
    keyboard.keys("C-c w").expect("C-c w is typed");
    thread::sleep(Duration::from_millis(300));
    gui.signal("INT").expect("SIGINT is sent");
    thread::sleep(Duration::from_millis(300));
    gui.signal("TERM").expect("SIGTERM is sent");
    assert!(
        gui.wait_exit(Duration::from_millis(300)).is_err(),
        "SIGTERM leaves the exit SIGINT started running"
    );
    let second = Instant::now();
    gui.signal("INT").expect("a second SIGINT is sent");
    let status = gui.wait_exit(Duration::from_secs(10)).expect("ned-editor ends");
    assert!(
        test_tools::ended_by_interrupt(status),
        "the second SIGINT ends ned: {status}"
    );
    assert!(
        second.elapsed() < Duration::from_secs(2),
        "at once, not once the wedge lets go: {:?}",
        second.elapsed()
    );
    println!(
        "window-smoke clipboard-keep: ok; copies outlive C-x C-c, SIGTERM and (always) SIGKILL, a replaced \
         copy and never start no keeper, a keeper refuses a copy the clipboard no longer holds and ends once \
         its selections are taken, and SIGINT again ends a stalled exit"
    );
}

fn keeper_run(sway: &Sway, private: &Private, persist: Option<&str>) -> Gui {
    let mut init = KEEPER_INIT.to_owned();
    if let Some(persist) = persist {
        init.push_str(&format!("ned.option.set(\"clipboard.persist\", \"{persist}\")\n"));
    }
    private.init_lua(&init).expect("init.lua is written");
    let mut gui = Gui::start(sway, private, &[], &[]).expect("ned-editor starts");
    gui.wait_for(Duration::from_secs(20), |l| {
        has(l, "startup-done") && frames(l) > 0
    })
    .expect("the editor starts");
    gui
}

fn keeper_by_hand(sway: &Sway, private: &Private, input: &[u8]) -> (String, ExitStatus) {
    let mut cmd = Command::new(support::gui());
    sway.client(private, &mut cmd);
    let mut keeper = cmd
        .arg("--keep-clipboard")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("the keeper starts");
    // Drop the pipe after the copy so the keeper sees EOF before we wait for its reply.
    keeper
        .stdin
        .take()
        .expect("its stdin")
        .write_all(input)
        .expect("the copy is written");
    let deadline = Instant::now() + Duration::from_secs(5);
    let stdout = keeper.stdout.take().expect("its stdout");
    let (answered, answers) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let mut answer = String::new();
        let read = BufReader::new(stdout).read_line(&mut answer).map(|_| answer);
        let _ = answered.send(read);
    });
    let answer = match answers.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(read) => read.expect("its answer"),
        Err(_) => {
            let _ = support::wait_or_kill(&mut keeper, Duration::ZERO);
            panic!("the keeper gave no answer");
        }
    };
    let status = support::wait_or_kill(&mut keeper, deadline.saturating_duration_since(Instant::now()))
        .expect("the keeper is waited for")
        .unwrap_or_else(|| panic!("the keeper did not end: {answer:?}"));
    (answer.trim_end().to_owned(), status)
}

fn kill_line(keyboard: &mut Keyboard, text: &str) {
    keyboard.type_text(text).expect("the text is typed");
    keyboard.keys("C-a C-k").expect("C-a C-k is typed");
}

fn keepers(private: &Private) -> Vec<u32> {
    let runtime = format!("XDG_RUNTIME_DIR={}", private.run().display());
    let lists = |file: &Path, wanted: &[u8]| {
        fs::read(file).is_ok_and(|bytes| bytes.split(|b| *b == 0).any(|item| item == wanted))
    };
    let entries = fs::read_dir("/proc").into_iter().flatten().flatten();
    entries
        .filter_map(|entry| {
            let pid = entry.file_name().to_str()?.parse().ok()?;
            let dir = entry.path();
            let keeps = lists(&dir.join("cmdline"), b"--keep-clipboard");
            (keeps && lists(&dir.join("environ"), runtime.as_bytes())).then_some(pid)
        })
        .collect()
}

fn keepers_settled(private: &Private, wanted: usize) -> usize {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let running = keepers(private).len();
        if running == wanted || Instant::now() >= deadline {
            return running;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

const WAYLAND_LOG: &str = "wayland-client.log";

/// Hyprland sends each selection to only one device per client.
#[derive(Debug, Default, PartialEq, Eq)]
struct DeviceRequests {
    data: usize,
    primary: usize,
    /// Each data-control read uses a separate connection, so this count can exceed one.
    data_control: usize,
}

impl DeviceRequests {
    /// libwayland 1.23 changed the object separator from `@` to `#`.
    fn of(log: &str) -> DeviceRequests {
        let mut found = DeviceRequests::default();
        for line in log.lines() {
            let Some((_, request)) = line.split_once("-> ") else {
                continue;
            };
            let Some((object, call)) = request.split_once(['@', '#']) else {
                continue;
            };
            let call = call.trim_start_matches(|c: char| c.is_ascii_digit());
            match (object.trim(), call) {
                ("wl_data_device_manager", c) if c.starts_with(".get_data_device(") => found.data += 1,
                ("zwp_primary_selection_device_manager_v1", c) if c.starts_with(".get_device(") => {
                    found.primary += 1;
                }
                ("ext_data_control_manager_v1" | "zwlr_data_control_manager_v1", c)
                    if c.starts_with(".get_data_device(") =>
                {
                    found.data_control += 1;
                }
                _ => {}
            }
        }
        found
    }
}

/// Under load a debug build can miss the 50 ms deadline. Retry only timeouts.
fn clipboard_reads(
    mut read: impl FnMut() -> Result<String, ned_display::ClipError>,
) -> Vec<Result<String, ned_display::ClipError>> {
    let mut tries = vec![read()];
    if matches!(tries[0], Err(ned_display::ClipError::Timeout)) {
        thread::sleep(Duration::from_millis(100));
        tries.push(read());
    }
    tries
}

#[test]
#[ignore = "needs sway and xkbcli; run by `cargo xtask window-smoke ime`"]
fn smoke_ime() {
    match std::env::var(ROLE).as_deref() {
        Ok("host") => return host::run(host::Check::Ime),
        Ok("im") => return input_method::run(),
        _ => {}
    }
    if !tools_present(&[]) {
        return;
    }
    let private = Private::new("ime").expect("a private directory");
    private.with_area_keys().expect("settings.toml is written");
    let sway = Sway::start(&private).expect("a private sway");
    let _keyboard = Keyboard::start(&sway, &private).expect("the virtual keyboard registers");
    // The input method binds first: sway focuses text inputs only once one exists.
    let mut im = Helper::start(&sway, &private, "smoke_ime", "im", "the input method");
    im.expect_prefix("bound");
    let mut host = Helper::start(&sway, &private, "smoke_ime", "host", "the UI host");
    host.expect_prefix("ready");

    assert_eq!(
        im.expect_prefix("active"),
        "active purpose 0",
        "the frame allows the IME for text"
    );
    host.say("ime off");
    im.expect(|l| l == "inactive", "the IME forbidden by the frame");
    host.say("ime terminal");
    assert_eq!(
        im.expect_prefix("active"),
        "active purpose 13",
        "a terminal's purpose"
    );
    host.say("ime on");
    assert_eq!(im.expect_prefix("active"), "active purpose 0");

    im.say("preedit にほん");
    im.expect_prefix("sent");
    assert_eq!(
        host.expect_prefix("preedit"),
        "preedit \"にほん\" Some((9, 9))",
        "the composition reaches the core with its cursor"
    );
    // winit precedes a commit with an empty preedit. The core must never see that clear alone.
    im.say("commit 日本");
    im.expect_prefix("sent");
    assert_eq!(
        host.next("the commit"),
        "text Ime \"日本\"",
        "the commit is IME text, with no clear before it"
    );
    // On cancellation the empty preedit must reach the core by the end of winit's batch.
    im.say("preedit か");
    im.expect_prefix("sent");
    assert_eq!(host.next("the next composition"), "preedit \"か\" Some((3, 3))");
    im.say("preedit ");
    im.expect_prefix("sent");
    assert_eq!(
        host.next("the cancel"),
        "preedit \"\" None",
        "the cancelled composition is cleared"
    );
    im.say("commit 本");
    im.expect_prefix("sent");
    assert_eq!(
        host.next("a direct commit"),
        "text Ime \"本\"",
        "nothing came between"
    );
    host.finish();
    im.finish();
    println!("window-smoke ime: ok; the input method followed ImeRequest, composed, committed and cancelled");
}

#[test]
#[ignore = "needs sway and xkbcli; run by `cargo xtask window-smoke blur`"]
fn smoke_blur() {
    if std::env::var_os(ROLE).is_some() {
        return host::run(host::Check::Blur);
    }
    if !tools_present(&[]) {
        return;
    }
    let (_private, _sway, _keyboard, host) = host_session("blur");
    println!(
        "{}",
        blur_followed(host, ned_platform::gui::blur::UNSUPPORTED_WAYLAND)
    );
}

#[allow(
    dead_code,
    reason = "window_smoke_main.rs runs it; this program's check runs under sway"
)]
pub(crate) fn blur_without_compositor() {
    let private = Private::new("blur").expect("a private directory");
    private.with_area_keys().expect("settings.toml is written");
    let mut host = Helper::start_without_compositor(&private, "smoke_blur", "host", "the UI host");
    host.expect_prefix("ready");
    let found = blur_followed(host, ned_platform::gui::blur::OFFERLESS);
    if ned_platform::gui::blur::glass_offered() {
        assert!(found.contains("asked through NSGlassEffectView"), "{found}");
    }
    println!("{found}");
}

fn blur_followed(mut host: Helper, unsupported: &str) -> String {
    let blurred = |host: &mut Helper| {
        host.say("blurred");
        host.expect(
            |l| l.starts_with("blurred ") || l.starts_with("note "),
            "the window's blur",
        )
    };
    host.say("blur on");
    host.expect_prefix("applied");
    let mut seen = String::from("blurred nothing");
    for _ in 0..50 {
        seen = blurred(&mut host);
        if seen != "blurred nothing" && !seen.starts_with("note frame.blur: window server radius unavailable")
        {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    if seen != format!("note {unsupported}") {
        assert!(
            seen.starts_with("blurred ") && seen != "blurred nothing",
            "the window asked: {seen}"
        );
        // AppKit can replace the frame view when decorations change.
        for change in ["", "decorations off", "decorations on"]
            .into_iter()
            .filter(|_| seen == "blurred NSGlassEffectView")
        {
            if !change.is_empty() {
                host.say(change);
                host.expect_prefix("applied");
            }
            let mut shown = String::new();
            for _ in 0..50 {
                host.say("glassed");
                shown = host.expect_prefix("glassed ");
                if shown != "glassed no" {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
            assert_ne!(shown, "glassed no", "the glass is shown (after `{change}`)");
        }
        host.say("blur radius");
        host.expect_prefix("applied");
        let mut radius = String::new();
        for _ in 0..50 {
            radius = blurred(&mut host);
            if radius.starts_with("blurred ")
                && radius != "blurred nothing"
                && radius != "blurred NSGlassEffectView"
            {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        assert!(
            radius.starts_with("blurred ")
                && radius != "blurred nothing"
                && radius != "blurred NSGlassEffectView",
            "numeric blur: {radius}"
        );
        host.say("blur zero");
        host.expect_prefix("applied");
        let mut after = String::new();
        for _ in 0..50 {
            after = blurred(&mut host);
            if after == "blurred nothing" {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(after, "blurred nothing", "withdrawn");
        host.finish();
        let asked = seen.trim_start_matches("blurred ");
        return format!(
            "window-smoke blur: ok; the window asked through {asked}, kept it as its decorations changed, then withdrew it"
        );
    }
    for change in ["blur off", "blur on"] {
        host.say(change);
        host.expect_prefix("applied");
        thread::sleep(Duration::from_millis(300));
    }
    for _ in 0..3 {
        assert_eq!(blurred(&mut host), "blurred nothing", "no second note");
    }
    host.finish();
    format!(
        "window-smoke blur: skipped; no blur to ask for, which Messages heard once (checked): {unsupported}"
    )
}

#[test]
#[ignore = "macOS only; run by `cargo xtask window-smoke quick`"]
fn smoke_quick() {
    if std::env::var_os(ROLE).is_some() {
        return host::run(host::Check::Quick);
    }
    println!(
        "window-smoke quick: skipped; {}",
        ned_platform::quick::UNSUPPORTED
    );
}

struct QuickState(Vec<String>);

impl QuickState {
    fn read(host: &mut Helper) -> QuickState {
        host.say("quick-state");
        let line = host.expect_prefix("quick-state");
        QuickState(line.split_whitespace().skip(1).map(str::to_owned).collect())
    }

    fn word(&self, name: &str) -> &str {
        let at = self
            .0
            .iter()
            .position(|w| w == name)
            .unwrap_or_else(|| panic!("{name} in {:?}", self.0));
        &self.0[at + 1]
    }

    fn flag(&self, name: &str) -> bool {
        self.word(name) == "true"
    }

    fn rect(&self, name: &str) -> [f64; 4] {
        let at = self.0.iter().position(|w| w == name).expect("a rectangle");
        let n = |i: usize| self.0[at + 1 + i].parse::<f64>().expect("a number");
        [n(0), n(1), n(2), n(3)]
    }
}

/// A host started over SSH may have the keyboard without being the active application.
#[allow(
    dead_code,
    reason = "window_smoke_main.rs runs it; this program's check is macOS's alone"
)]
pub(crate) fn quick_without_compositor() {
    let private = Private::new("quick").expect("a private directory");
    private.with_area_keys().expect("settings.toml is written");
    let mut host = Helper::start_without_compositor(&private, "smoke_quick", "host", "the UI host");
    host.expect_prefix("ready");
    let wait_settled = |host: &mut Helper, visible: bool| {
        let mut midway = 0;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let state = QuickState::read(host);
            if state.0.first().is_some_and(|w| w == "none") {
                assert!(Instant::now() < deadline, "no quick terminal's window");
                thread::sleep(Duration::from_millis(20));
                continue;
            }
            let (frame, shown, hidden) = (state.rect("frame"), state.rect("shown"), state.rect("hidden"));
            if !visible && state.flag("sliding") {
                assert!(
                    !state.flag("key"),
                    "the sliding panel kept the keyboard: {:?}",
                    state.0
                );
            }
            if state.flag("sliding") && frame[1] != shown[1] && frame[1] != hidden[1] {
                midway += 1;
            }
            if !state.flag("sliding") && state.flag("visible") == visible {
                return (state, midway);
            }
            assert!(Instant::now() < deadline, "the slide ended: {:?}", state.0);
            thread::sleep(Duration::from_millis(5));
        }
    };
    host.say("quick 2 shown top 40");
    host.expect_prefix("applied");
    let (shown_state, midway_in) = wait_settled(&mut host, true);
    let s = &shown_state;
    assert!(
        s.flag("panel") && s.flag("nonactivating"),
        "a non-activating panel: {:?}",
        s.0
    );
    assert!(
        s.flag("spaces") && s.flag("fullscreen"),
        "every Space and full screen: {:?}",
        s.0
    );
    assert_eq!(s.word("level"), "3", "the floating level");
    assert!(s.flag("key"), "it has the keyboard: {:?}", s.0);
    let (frame, shown, hidden) = (s.rect("frame"), s.rect("shown"), s.rect("hidden"));
    assert_eq!(frame, shown, "at its frame");
    assert_eq!(
        hidden[1] + hidden[3],
        shown[1],
        "hidden just above the screen's usable top"
    );
    assert_eq!((hidden[0], hidden[2], hidden[3]), (shown[0], shown[2], shown[3]));
    let active = s.flag("active");
    host.say("quick 2 hidden top 40");
    host.expect_prefix("applied");
    let (hidden_state, midway_out) = wait_settled(&mut host, false);
    assert_eq!(hidden_state.rect("frame"), hidden, "past the edge");
    assert!(!hidden_state.flag("key"));
    host.say("quick 2 shown top 40");
    host.expect_prefix("applied");
    let (again, _) = wait_settled(&mut host, true);
    assert!(again.flag("key"), "shown again: {:?}", again.0);
    host.finish();
    println!(
        "window-smoke quick: ok; a non-activating panel (level 3, every Space, full screen) slid in from the top \
         ({midway_in} midway frames) to {shown:?} with the keyboard, ned active: {active}, slid out \
         ({midway_out} midway frames) and was ordered out, then shown again"
    );
}

#[test]
#[ignore = "needs sway and xkbcli; run by `cargo xtask window-smoke opacity`"]
fn smoke_opacity() {
    if std::env::var_os(ROLE).is_some() {
        return host::run(host::Check::Opacity);
    }
    if !tools_present(&[]) {
        return;
    }
    let (private, sway, _keyboard, mut host) = host_session("opacity");
    fs::create_dir_all(shots_dir()).expect("the screenshots' directory");
    let pixel = || sway.pixel(&private, 200, 200).expect("grim");
    let settle = |until: &dyn Fn([u8; 3]) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(10);
        let (mut last, mut since) = (pixel(), Instant::now());
        loop {
            thread::sleep(Duration::from_millis(100));
            let now = pixel();
            if now != last {
                (last, since) = (now, Instant::now());
            }
            if (until(last) && since.elapsed() >= Duration::from_millis(500)) || Instant::now() > deadline {
                return last;
            }
        }
    };
    let mut seen = Vec::new();
    for (step, opacity) in [70, 100, 70, 100, 70].into_iter().enumerate() {
        if step > 0 {
            host.say(&format!("opacity {opacity}"));
            host.expect_prefix("applied");
        }
        let first = seen.first().copied();
        let shown = settle(&|p| match first {
            None => true,
            Some(translucent) => (p == translucent) == (opacity < 100),
        });
        let shot = shots_dir().join(format!("opacity-{step}-{opacity}.png"));
        sway.screenshot(&private, &shot).expect("grim");
        println!(
            "window-smoke opacity: step {step} at {opacity}: {shown:?}, {}",
            shot.display()
        );
        seen.push(shown);
    }
    host.finish();
    assert_ne!(seen[0], seen[1], "100 shows another background than 70: {seen:?}");
    assert_eq!(
        seen[2], seen[0],
        "back at 70 the window is translucent again: {seen:?}"
    );
    assert_eq!(seen[3], seen[1], "{seen:?}");
    assert_eq!(seen[4], seen[0], "{seen:?}");
    println!("window-smoke opacity: ok; 70 → 100 → 70 → 100 → 70 shown as {seen:?}");
}

#[test]
#[ignore = "needs sway and xkbcli; run by `cargo xtask window-smoke picture`"]
fn smoke_picture() {
    if std::env::var_os(ROLE).is_some() {
        return host::run(host::Check::Picture);
    }
    if !tools_present(&[]) {
        return;
    }
    let (_private, _sway, _keyboard, mut host) = host_session("picture");
    // Textures made, frames presented, textures being made.
    let pictured = |host: &mut Helper| {
        host.say("pictured");
        let line = host.expect(|l| l.starts_with("pictured "), "the window's pictures");
        let mut counts = line
            .trim_start_matches("pictured ")
            .split(' ')
            .map(|n| n.parse::<u64>().expect("a count"));
        let mut next = || counts.next().unwrap_or(0);
        (next(), next(), next())
    };
    let (_, before, _) = pictured(&mut host);
    host.say("picture");
    host.expect_prefix("applied");
    let started = Instant::now();
    let mut seen = (0, before, 0);
    // A frame that waited for the texture would already show the picture.
    let mut meanwhile = 0;
    while started.elapsed() < Duration::from_secs(10) {
        seen = pictured(&mut host);
        if seen.0 == 1 {
            break;
        }
        if seen.2 == 1 {
            meanwhile = seen.1 - before;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(seen.0, 1, "the picture's texture is made");
    assert!(
        meanwhile > 0,
        "a frame was presented while a worker made the texture: {before} frames, then {seen:?}"
    );
    host.finish();
    println!(
        "window-smoke picture: ok; a 16 MiB picture ready after {:?}, {meanwhile} frames presented while it was made",
        started.elapsed(),
    );
}

#[test]
#[ignore = "needs sway and xkbcli; run by `cargo xtask window-smoke decorations`"]
fn smoke_decorations() {
    if std::env::var_os(ROLE).is_some() {
        return host::run(host::Check::Decorations);
    }
    if !tools_present(&[]) {
        return;
    }
    let (private, _sway, _keyboard, mut host) = host_session("decorations");
    // sway decides the decorations of tiled windows; floating ones choose their own.
    swaymsg(&private, "for_window [app_id=\"ned\"] floating enable");
    swaymsg(&private, "[app_id=\"ned\"] floating enable");
    let mut windows = settled_report(&mut host, 1);
    let first = windows.remove(0);
    assert!(
        first.contains("decorated true") && first.ends_with("remaximized 0"),
        "{first}"
    );
    // Sway may ignore the maximize request. Use the actual window state as the baseline.
    let maximized = first.starts_with("maximized true");
    let after = |changes: u32, decorated: bool| {
        first
            .replace("decorated true", &format!("decorated {decorated}"))
            .replace(
                "remaximized 0",
                &format!("remaximized {}", if maximized { changes } else { 0 }),
            )
    };

    host.say("decorations off");
    host.expect_prefix("applied");
    assert_eq!(
        settled_report(&mut host, 1),
        [after(1, false)],
        "the decorations went; nothing else changed"
    );

    host.say("frames 2");
    host.expect_prefix("ready");
    let both = settled_report(&mut host, 2);
    assert_eq!(both[0], after(1, false));
    assert!(
        both[1].contains("decorated false"),
        "a window opened later gets the change too: {both:?}"
    );

    host.say("decorations on");
    host.expect_prefix("applied");
    let both = settled_report(&mut host, 2);
    assert_eq!(both[0], after(2, true), "back as it was");
    assert!(both[1].contains("decorated true"), "{both:?}");

    host.say("frames 1");
    assert_eq!(
        settled_report(&mut host, 1),
        [after(2, true)],
        "the second frame's window closed"
    );
    host.finish();
    let state = if maximized {
        "maximized, and maximized again by both changes"
    } else {
        "not maximized (the compositor has no maximized state), so maximized again by neither; the re-zoom is unit-tested"
    };
    println!(
        "window-smoke decorations: ok; decorations off and on, also for a later window; the window was {state}"
    );
}

#[allow(
    dead_code,
    reason = "window_smoke_main.rs runs it; this program's check runs under sway"
)]
pub(crate) fn decorations_without_compositor() {
    let private = Private::new("decorations").expect("a private directory");
    private.with_area_keys().expect("settings.toml is written");
    let mut host = Helper::start_without_compositor(&private, "smoke_decorations", "host", "the UI host");
    // AppKit can focus the window before its first frame. Reports need both.
    let mut waiting = vec!["focus true", "ready"];
    while !waiting.is_empty() {
        let line = host.expect(|l| waiting.contains(&l), "the window's focus and its first frame");
        waiting.retain(|w| *w != line);
    }
    let first = settled_report(&mut host, 1).remove(0);
    let (size, rest) = split_size(&first);
    assert_eq!(rest, "maximized true decorated true remaximized 0", "{first}");
    assert_fitted(&mut host, "fitted yes", "made decorated and zoomed");

    host.say("decorations off");
    host.expect_prefix("applied");
    let off = settled_report(&mut host, 1).remove(0);
    let (off_size, rest) = split_size(&off);
    assert_eq!(rest, "maximized true decorated false remaximized 1", "{off}");
    assert!(
        off_size.0 == size.0 && off_size.1 > size.1,
        "the content took the title bar's room: {first} → {off}"
    );

    host.say("frames 2");
    host.expect_prefix("ready");
    let both = settled_report(&mut host, 2);
    assert_eq!(both[0], off);
    assert!(
        both[1].contains("decorated false"),
        "a window opened later gets the change too: {both:?}"
    );

    host.say("decorations on");
    host.expect_prefix("applied");
    let back = first.replace("remaximized 0", "remaximized 2");
    let both = settled_report(&mut host, 2);
    assert_eq!(both[0], back, "back as it was, maximized again");
    assert!(both[1].contains("decorated true"), "{both:?}");
    // AppKit can leave the first rows hidden under the restored title bar.
    assert_fitted(
        &mut host,
        "fitted yes yes",
        "the title bar came back on the zoomed window",
    );

    host.say("frames 1");
    assert_eq!(
        settled_report(&mut host, 1),
        [back],
        "the second frame's window closed"
    );
    host.finish();
    println!(
        "window-smoke decorations: ok; decorations off and on, also for a later window; the zoomed window \
         stayed zoomed, its content {}x{} without the title bar and {}x{} with it, below the bar",
        off_size.0, off_size.1, size.0, size.1
    );
}

#[allow(dead_code, reason = "window_smoke_main.rs's check runs it")]
fn assert_fitted(host: &mut Helper, wanted: &str, when: &str) {
    host.say("fitted");
    let fitted = host.expect_prefix("fitted ");
    assert_eq!(fitted, wanted, "the content lies below the title bar when {when}");
}

#[allow(dead_code, reason = "window_smoke_main.rs's check reads it")]
fn split_size(report: &str) -> ((u32, u32), String) {
    let mut size = (0, 0);
    let mut rest = Vec::new();
    let mut words = report.split(' ');
    while let Some(word) = words.next() {
        if word == "size" {
            let (w, h) = words.next().and_then(|s| s.split_once('x')).expect("a size WxH");
            size = (w.parse().expect("a width"), h.parse().expect("a height"));
        } else {
            rest.push(word);
        }
    }
    (size, rest.join(" "))
}

#[test]
#[ignore = "needs sway and xkbcli; run by `cargo xtask window-smoke frame-raise`"]
fn smoke_frame_raise() {
    if std::env::var_os(ROLE).is_some() {
        return host::run(host::Check::FrameRaise);
    }
    if !tools_present(&[]) {
        return;
    }
    let (private, sway, mut keyboard, mut host) = host_session("frame_raise");
    host.say("frames 2");
    host.expect_prefix("ready");
    host.expect(|l| l == "frame-focus 2 true", "sway focuses the second window");

    host.say("raise 1");
    host.expect_prefix("raised");
    let deadline = Instant::now() + ANSWER;
    while !sway_urgent(&private, "ned smoke host 1") {
        assert!(
            Instant::now() < deadline,
            "the window kept behind asks for attention"
        );
        thread::sleep(Duration::from_millis(50));
    }
    // Without a seat in winit's token, sway 1.12 marks the window urgent.
    // Sway can signal urgency before the UI's focus timeout expires.
    thread::sleep(2 * ned_ui::RAISE_WAIT);
    host.say("core-focus");
    assert_eq!(
        host.expect_prefix("core-focus "),
        "core-focus 2",
        "the window stayed behind: the core's focus stays with the window that has the system's"
    );

    swaymsg(&private, "[title=\"ned smoke host 1\"] focus");
    host.expect(
        |l| l == "frame-focus 1 true",
        "the selected window reports the focus",
    );
    host.say("core-focus");
    assert_eq!(
        host.expect_prefix("core-focus "),
        "core-focus 1",
        "the core's focus followed the window"
    );
    host.finish();
    frame_raise_in_the_real_core(&private, &sway, &mut keyboard);
    println!(
        "window-smoke frame-raise: ok; a raise sway keeps behind asks for attention and leaves the core's focus (the stand-in's and ned-editor's: keys typed next edit the focused window's frame), which follows once the window manager focuses the window"
    );
}

fn frame_raise_in_the_real_core(private: &Private, sway: &Sway, keyboard: &mut Keyboard) {
    private
        .init_lua("ned.opt.frame.title = \"%b\"\n")
        .expect("init.lua is written");
    let first = private.file("a.txt", "a\n").expect("the fixture is written");
    let second = private.file("b.txt", "b\n").expect("the fixture is written");
    let mut gui = Gui::start(sway, private, &["a.txt"], &[]).expect("ned-editor starts");
    gui.wait_for(Duration::from_secs(20), |l| {
        has(l, "startup-done") && frames(l) > 0
    })
    .expect("the editor starts");
    until_sway(private, "sway focuses the first window", |windows| {
        focused(windows, "a.txt")
    });

    keyboard.keys("C-x 5 2").expect("C-x 5 2 is typed");
    until_sway(
        private,
        "the second frame's window opens and takes the focus",
        |windows| {
            let newest = windows.iter().max_by_key(|w| w["id"].as_u64());
            windows.len() == 2 && newest.is_some_and(|w| w["focused"] == true)
        },
    );
    keyboard.keys("C-x C-f C-a C-k").expect("C-x C-f is typed");
    keyboard
        .type_text(&second.display().to_string())
        .expect("the file name is typed");
    keyboard.keys("RET").expect("RET is typed");
    until_sway(private, "the second window shows b.txt", |windows| {
        focused(windows, "b.txt")
    });

    keyboard.keys("C-x 5 o").expect("C-x 5 o is typed");
    until_sway(private, "the first window asks for attention", |windows| {
        windows
            .iter()
            .any(|w| w["name"] == "a.txt" && w["urgent"] == true && w["focused"] == false)
    });
    // Let the UI finish waiting for focus before checking where the keys go.
    thread::sleep(2 * ned_ui::RAISE_WAIT);
    keyboard.type_text("X").expect("X is typed");
    keyboard.keys("C-x C-s").expect("C-x C-s is typed");
    until_text(&second, "Xb\n", "the keys still edit the second frame's buffer");
    assert_eq!(
        fs::read_to_string(&first).expect("a.txt reads"),
        "a\n",
        "the raised frame's buffer is untouched"
    );

    swaymsg(private, "[title=\"^a\\.txt$\"] focus");
    until_sway(private, "sway focuses the first window", |windows| {
        focused(windows, "a.txt")
    });
    // Allow the focus report to reach the core before typing.
    thread::sleep(Duration::from_millis(300));
    keyboard.type_text("Y").expect("Y is typed");
    keyboard.keys("C-x C-s").expect("C-x C-s is typed");
    until_text(&first, "Ya\n", "the core's focus followed the window");
    assert_eq!(fs::read_to_string(&second).expect("b.txt reads"), "Xb\n");
}

#[test]
#[ignore = "needs private sway; run by `cargo xtask window-smoke window-pop`"]
fn smoke_window_pop() {
    if !tools_present(&[]) {
        return;
    }
    let private = Private::new("window-pop").expect("private directories");
    private
        .init_lua("ned.opt.frame.title = \"%b\"\n")
        .expect("frame titles");
    private.file("draft.txt", "First draft\n").expect("draft");
    let notes = private.file("notes.txt", "Review notes\n").expect("notes");
    let sway = Sway::start(&private).expect("private sway");
    let mut keyboard = Keyboard::start(&sway, &private).expect("keyboard");
    let temp = private.run().to_str().expect("runtime path");
    let mut gui = Gui::start(
        &sway,
        &private,
        &["draft.txt"],
        &[("TEMP", temp), ("TMP", temp), ("TMPDIR", temp)],
    )
    .expect("ned-editor starts");
    gui.wait_for(ANSWER, |log| has(log, "startup-done") && frames(log) > 0)
        .expect("startup");
    fs::create_dir_all(shots_dir()).expect("screenshot directory");
    let shot = |name: &str| {
        sway.screenshot(&private, &shots_dir().join(name))
            .expect("screenshot")
    };

    keyboard
        .keys("C-x 3 C-x o C-x C-f C-a C-k")
        .expect("visit in right split");
    keyboard
        .type_text(notes.to_str().expect("fixture path"))
        .expect("file name");
    keyboard.keys("RET").expect("open");
    until_sway(&private, "notes in right split", |windows| {
        focused(windows, "notes.txt")
    });
    shot("1-split.png");
    keyboard.keys("C-x 5 P").expect("pop out");
    until_sway(&private, "notes in its own frame", |windows| {
        windows.len() == 2
            && focused(windows, "notes.txt")
            && windows.iter().any(|w| w["name"] == "draft.txt")
    });
    shot("2-popped-out.png");
    keyboard.keys("C-x 5 i").expect("pop in");
    until_sway(&private, "focus back on notes", |windows| {
        windows.len() == 1 && focused(windows, "notes.txt")
    });
    shot("3-restored.png");
    keyboard.keys("C-x o").expect("select sibling");
    until_sway(&private, "draft still in left split", |windows| {
        focused(windows, "draft.txt")
    });
}

fn until_sway(private: &Private, why: &str, done: impl Fn(&[serde_json::Value]) -> bool) {
    let deadline = Instant::now() + ANSWER;
    loop {
        let windows = sway_windows(private);
        if done(&windows) {
            return;
        }
        let names: Vec<_> = windows.iter().map(|w| w["name"].to_string()).collect();
        assert!(Instant::now() < deadline, "{why}: sway shows {names:?}");
        thread::sleep(Duration::from_millis(50));
    }
}

fn focused(windows: &[serde_json::Value], title: &str) -> bool {
    windows.iter().any(|w| w["focused"] == true && w["name"] == title)
}

fn until_text(path: &Path, text: &str, why: &str) {
    let deadline = Instant::now() + ANSWER;
    loop {
        let now = fs::read_to_string(path).unwrap_or_default();
        if now == text {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{why}: {} holds {now:?}",
            path.display()
        );
        thread::sleep(Duration::from_millis(50));
    }
}

fn sway_urgent(private: &Private, title: &str) -> bool {
    sway_windows(private)
        .iter()
        .any(|w| w["name"] == title && w["urgent"] == true)
}

fn sway_windows(private: &Private) -> Vec<serde_json::Value> {
    fn collect(node: &serde_json::Value, out: &mut Vec<serde_json::Value>) {
        if node["pid"].is_u64() {
            out.push(node.clone());
        }
        for child in ["nodes", "floating_nodes"]
            .iter()
            .filter_map(|key| node[*key].as_array())
            .flatten()
        {
            collect(child, out);
        }
    }
    let out = sway_command(private)
        .args(["-t", "get_tree", "-r"])
        .output()
        .expect("swaymsg runs");
    let tree: serde_json::Value = serde_json::from_slice(&out.stdout).expect("sway's tree");
    let mut windows = Vec::new();
    collect(&tree, &mut windows);
    windows
}

#[test]
#[ignore = "needs sway and xkbcli; run by `cargo xtask window-smoke first-font`"]
fn smoke_first_font() {
    if std::env::var_os(ROLE).is_some() {
        return host::run(host::Check::FirstFont);
    }
    if !tools_present(&[]) {
        return;
    }
    // Simulate init.lua overriding settings.toml before `startup.done`.
    let (_private, _sway, _keyboard, mut host) = host_session("first_font");
    host.say("first");
    let first = host.expect_prefix("first ");
    let epoch = |at: usize| {
        first
            .split(' ')
            .nth(at)
            .and_then(|epoch| epoch.parse::<u64>().ok())
            .unwrap_or_else(|| panic!("no epoch at {at}: {first}"))
    };
    let (laid_out, measured) = (epoch(1), epoch(2));
    assert!(
        measured > 1,
        "init.lua's font was measured after settings.toml's: {first}"
    );
    assert!(
        laid_out >= measured,
        "the first frame is laid out on init.lua's font: {first}"
    );
    host.finish();
    println!(
        "window-smoke first-font: ok; the first frame was laid out on metrics epoch {laid_out}, init.lua's font's {measured}"
    );
}

#[test]
#[ignore = "needs sway and xkbcli; run by `cargo xtask window-smoke first-size`"]
fn smoke_first_size() {
    if std::env::var_os(ROLE).is_some() {
        return host::run(host::Check::FirstSize);
    }
    if !tools_present(&[]) {
        return;
    }
    // The window shows with its first frame, floating: sway sizes tiled windows itself.
    let (private, _sway, _keyboard, mut host) = host_unshown("first_size", None);
    swaymsg(&private, "for_window [app_id=\"ned\"] floating enable");
    let opened = settled_report(&mut host, 1);
    assert!(
        opened[0].contains("size 640x480"),
        "the window is made with settings.toml's size: {opened:?}"
    );

    host.say("size 900x700");
    host.expect_prefix("applied");
    host.expect(|l| l == "focus true", "the window's focus");
    let sized = settled_report(&mut host, 1);
    assert!(
        sized[0].contains("size 900x700"),
        "the first frame's window has init.lua's size: {sized:?}"
    );
    host.say("first");
    let first = host.expect_prefix("first ");
    assert!(
        !first.starts_with("first none"),
        "the first frame showed: {first}"
    );

    // Later, `frame.size` sizes the windows made after it.
    host.say("size 1000x750");
    host.expect_prefix("applied");
    assert_eq!(
        settled_report(&mut host, 1),
        sized,
        "a shown window keeps its size"
    );
    host.finish();
    println!(
        "window-smoke first-size: ok; the window opened at {} and took init.lua's 900x700 before its first frame",
        opened[0]
    );
}

#[test]
#[ignore = "needs sway and xkbcli; run by `cargo xtask window-smoke frame-font`"]
fn smoke_frame_font() {
    if std::env::var_os(ROLE).is_some() {
        return host::run(host::Check::FrameFont);
    }
    if !tools_present(&[]) {
        return;
    }
    let (private, sway, _keyboard, mut host) = host_session("frame_font");
    host.say("own 14");
    host.say("frames 2");
    host.expect_prefix("ready");
    let deadline = Instant::now() + ANSWER;
    let drawn = loop {
        host.say("drawn");
        let line = host.expect_prefix("drawn ");
        let windows: Vec<(f32, u16)> = line
            .trim_start_matches("drawn ")
            .split(' ')
            .filter_map(|w| {
                let (size, cell_h) = w.split_once('@')?;
                Some((size.parse().ok()?, cell_h.parse().ok()?))
            })
            .collect();
        if windows.len() == 2 {
            break windows;
        }
        assert!(Instant::now() < deadline, "both windows draw: {line}");
        thread::sleep(Duration::from_millis(100));
    };
    let [(global, global_h), (own, own_h)] = drawn[..] else {
        panic!("two windows: {drawn:?}");
    };
    assert!(
        (global - 10.5).abs() < 0.01,
        "the first window's first frame at the global size: {drawn:?}"
    );
    assert!(
        (own - 14.0).abs() < 0.01 && own_h > global_h,
        "the second window's first frame laid out on, and drawn at, its own size: {drawn:?}"
    );
    let shot = shots_dir().join("frame-font.png");
    fs::create_dir_all(shots_dir()).expect("the screenshots' directory");
    sway.screenshot(&private, &shot).expect("grim");
    host.finish();
    println!(
        "window-smoke frame-font: ok; first frames at {global} pt ({global_h} px rows) and {own} pt ({own_h} px rows); {}",
        shot.display()
    );
}

#[test]
#[ignore = "needs sway and xkbcli; run by `cargo xtask window-smoke render-backend`"]
fn smoke_render_backend() {
    if std::env::var_os(ROLE).is_some() {
        return host::run(host::Check::RenderBackend);
    }
    if !tools_present(&[]) {
        return;
    }
    let (private, sway, _keyboard, mut host) = host_unshown("render_backend", None);
    let said = backends_switched(&mut host, ("vulkan", "Vulkan"), "metal");
    let shot = shots_dir().join("render-backend.png");
    fs::create_dir_all(shots_dir()).expect("the screenshots' directory");
    sway.screenshot(&private, &shot).expect("grim");
    host.finish();
    println!("{said}; {}", shot.display());
}

/// This macOS build lacks MoltenVK, so Vulkan must fall back to auto.
#[allow(
    dead_code,
    reason = "window_smoke_main.rs runs it; this program's check runs under sway"
)]
pub(crate) fn render_backend_without_compositor() {
    let private = Private::new("render_backend").expect("a private directory");
    private.with_area_keys().expect("settings.toml is written");
    let mut host = Helper::start_without_compositor(&private, "smoke_render_backend", "host", "the UI host");
    host.expect_prefix("ready");
    let said = backends_switched(&mut host, ("metal", "Metal"), "vulkan");
    host.finish();
    println!("{said}");
}

fn backends_switched(host: &mut Helper, first: (&str, &str), absent: &str) -> String {
    let (name, api) = first;
    let changed = host.expect_prefix("gpu changed ");
    assert!(
        changed.starts_with(&format!("gpu changed {name} refused None on ")),
        "{changed}"
    );
    let initial = device(host, |gpu| gpu.devices == 2 && gpu.frames > 0);
    assert_eq!(
        (&*initial.asked, &*initial.on, &*initial.first),
        (name, api, name),
        "the first frame waited for init.lua's backend: {initial:?}"
    );

    host.say("backend auto");
    let changed = host.expect_prefix("gpu changed ");
    assert!(
        changed.starts_with("gpu changed auto refused None on "),
        "{changed}"
    );
    let auto = device(host, |gpu| gpu.devices == 3 && gpu.frames > initial.frames);
    assert_eq!((&*auto.asked, &*auto.on), ("auto", api), "{auto:?}");

    host.say(&format!("backend {absent}"));
    let fell = host.expect_prefix("gpu changed ");
    assert!(
        fell.starts_with(&format!("gpu changed {absent} refused Some(")),
        "{fell}"
    );
    let fallen = device(host, |gpu| gpu.devices == 4 && gpu.frames > auto.frames);
    assert_eq!(
        (&*fallen.asked, &*fallen.on),
        (absent, api),
        "auto's device: {fallen:?}"
    );
    format!(
        "window-smoke render-backend: ok; the first frame on init.lua's {name}, then auto on a new device ({}), then {absent} fell back to auto's ({} frames)",
        changed.rsplit(" on ").next().unwrap_or_default(),
        fallen.frames,
    )
}

#[derive(Debug)]
struct Device {
    /// Requested `render.backend`.
    asked: String,
    /// The backend its adapter is on.
    on: String,
    /// Backend requested for the first presented frame.
    first: String,
    /// Includes the initial device.
    devices: u32,
    frames: u64,
}

fn device(host: &mut Helper, done: impl Fn(&Device) -> bool) -> Device {
    let deadline = Instant::now() + ANSWER;
    loop {
        host.say("device");
        let line = host.expect_prefix("device ");
        let words: Vec<&str> = line.split(' ').collect();
        let device = match words[..] {
            [_, asked, on, first, devices, frames] => Device {
                asked: asked.to_owned(),
                on: on.to_owned(),
                first: first.to_owned(),
                devices: devices.parse().expect("a count"),
                frames: frames.parse().expect("a count"),
            },
            _ => panic!("a device line: {line}"),
        };
        if done(&device) {
            return device;
        }
        assert!(Instant::now() < deadline, "the device did not come: {device:?}");
        thread::sleep(Duration::from_millis(100));
    }
}

/// Wait for matching reports because the compositor replies with its own configure.
fn settled_report(host: &mut Helper, count: usize) -> Vec<String> {
    let mut last: Vec<String> = Vec::new();
    for _ in 0..20 {
        host.say("report");
        let report = host.expect_prefix("windows ");
        let windows: Vec<String> = report
            .trim_start_matches("windows ")
            .split(" | ")
            .filter(|w| !w.is_empty())
            .map(str::to_owned)
            .collect();
        if windows.len() == count && windows == last {
            return windows;
        }
        last = windows;
        thread::sleep(Duration::from_millis(150));
    }
    panic!("the windows did not settle at {count}: {last:?}");
}

fn sway_command(private: &Private) -> Command {
    let entries = fs::read_dir(private.run()).expect("the runtime directory");
    let socket = support::sway_ipc_socket(entries).expect("sway's IPC socket");
    let mut cmd = Command::new("swaymsg");
    private.isolate(&mut cmd);
    cmd.arg("-s").arg(socket);
    cmd
}

fn swaymsg(private: &Private, command: &str) {
    let status = sway_command(private)
        .arg(command)
        .stdout(Stdio::null())
        .status()
        .expect("swaymsg runs");
    assert!(status.success(), "swaymsg {command}: {status}");
}

#[test]
#[ignore = "needs sway and xkbcli; run by `cargo xtask window-smoke rescue`"]
fn smoke_rescue() {
    if !tools_present(&[]) {
        return;
    }
    let private = Private::new("rescue").expect("a private directory");
    private.with_area_keys().expect("settings.toml is written");
    private
        .file("README.md", "# Rescue\n")
        .expect("the fixture is written");
    private
        .init_lua("ned.keymap.set(\"global\", \"C-c w\", \"test.wedge\")\n")
        .expect("init.lua is written");
    let sway = Sway::start(&private).expect("a private sway");
    let mut keyboard = Keyboard::start(&sway, &private).expect("the virtual keyboard registers");
    let mut gui = Gui::start(&sway, &private, &["README.md"], &[]).expect("ned-editor starts");
    gui.wait_for(Duration::from_secs(20), |l| {
        has(l, "startup-done") && frames(l) > 0
    })
    .expect("the editor starts");
    let typed = "unsaved work ";
    keyboard.type_text(typed).expect("the text is typed");
    gui.wait_quiet(Duration::from_millis(300), Duration::from_secs(5))
        .expect("the typed text is drawn");

    keyboard.keys("C-c w").expect("C-c w is typed");
    let wedged = Instant::now();
    thread::sleep(Duration::from_millis(300));
    keyboard.keys("C-g").expect("C-g is typed");
    // The overlay comes 2 s after the interrupt the core cannot answer.
    thread::sleep(Duration::from_millis(2500));
    let shots = shots_dir();
    fs::create_dir_all(&shots).expect("the screenshot directory");
    let shot = shots.join("rescue-overlay.png");
    sway.screenshot(&private, &shot).expect("grim");
    keyboard.type_text("w").expect("w is typed");
    let copy = wait_for_copy(&private.state().join("rescue"), Duration::from_secs(5))
        .expect("a rescue copy of README.md is written");
    let text = fs::read_to_string(&copy).expect("the copy reads");
    assert!(
        text.starts_with(typed) && text.ends_with("# Rescue\n"),
        "the copy holds the unsaved text: {text:?}"
    );
    let manifest = fs::read_to_string(copy.with_file_name("MANIFEST")).expect("the manifest reads");
    assert!(manifest.contains("README.md"), "{manifest}");

    // `test.wedge` holds the core for 5 s.
    let unwedged = wedged + Duration::from_secs(6);
    thread::sleep(unwedged.saturating_duration_since(Instant::now()));
    keyboard.keys("C-x C-c").expect("C-x C-c is typed");
    gui.wait_echo(Duration::from_secs(10), "Save file ")
        .expect("the save question shows");
    keyboard.type_text("n").expect("the save question is answered");
    gui.wait_exit_question(Duration::from_secs(10))
        .expect("the exit question shows");
    keyboard.type_text("y").expect("the exit question is answered");
    let status = gui.wait_exit(Duration::from_secs(10)).expect("ned-editor ends");
    assert!(status.success(), "a clean exit after the rescue: {status}");
    println!(
        "window-smoke rescue: ok; copy {} written while the core was wedged; screenshot {}",
        copy.display(),
        shot.display()
    );
}

fn wait_for_copy(root: &Path, limit: Duration) -> Option<PathBuf> {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        let dirs = fs::read_dir(root).ok().into_iter().flatten().flatten();
        let found = dirs.map(|d| d.path()).find_map(|dir| {
            let manifest = fs::read_to_string(dir.join("MANIFEST")).ok()?;
            let copy = manifest.lines().find_map(|line| {
                let mut fields = line.split('\t');
                let (copy, buffer) = (fields.next()?, fields.next()?);
                (buffer == "README.md").then(|| dir.join(copy))
            })?;
            copy.exists().then_some(copy)
        });
        if found.is_some() {
            return found;
        }
        thread::sleep(Duration::from_millis(50));
    }
    None
}

/// The check drives the stand-in core over stdin and reads its reports on stdout.
pub(crate) mod host {
    use super::*;

    use ned_base::{BufferId, FrameId, InputSeq, InterruptState, Version, ViewId, WireId};
    use std::collections::HashMap;

    use ned_display::{
        ClipSelection, ClipboardClient, CorePhase, CoreStatus, EchoSnap, FrameSnap, Image, ImageFit, ImageId,
        ImePurpose, ImeRequest, InputEvent, InputLane, KeyboardOpts, LifecycleEvent, MetricsTable, Pixels,
        PointSize, Publisher, QuickEdge, QuickSpec, RectPx, RenderBackend, Rgba, Snapshot, StyleId,
        StyleTable, TextView, UiMsg, ViewContent, ViewGeom, ViewSnap, WindowSpec, WriteOpts, input_lane,
        publish_channel,
    };
    use ned_platform::gui::window::WindowOpts;
    use ned_render::Scene;
    use ned_ui::{EarlyConfig, FontChange, FontSourceChoice, Ui, UiHandle, UiInit, UiOptions};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Check {
        Clipboard,
        Ime,
        Decorations,
        FirstFont,
        FirstSize,
        FrameFont,
        RenderBackend,
        FrameRaise,
        Blur,
        Picture,
        Opacity,
        Quick,
    }

    pub fn run(check: Check) {
        let ui = Ui::new_on_any_thread(UiOptions {
            process_start: Instant::now(),
            fonts: FontSourceChoice::Config(support::fonts_conf()),
            present_timing: false,
        })
        .expect("the UI starts");
        let handle = ui.handle();
        let (publisher, snapshots) =
            publish_channel(Snapshot::default(), handle.snapshot_waker(), Arc::new(|| {}));
        let (input, lane) = input_lane();
        let mut early = EarlyConfig {
            window: WindowOpts {
                maximized: check == Check::Decorations,
                ..WindowOpts::default()
            },
            ..EarlyConfig::default()
        };
        let mut spec = WindowSpec {
            maximized: early.window.maximized,
            ..WindowSpec::default()
        };
        let mut late_font = None;
        let mut late_backend = None;
        if check == Check::FirstFont {
            early.font.size_pt = 10.0;
            // Only the fonts hold the first frame back.
            early.first_frame_deadline = Duration::from_secs(20);
            late_font = Some(FontChange {
                family: early.font.family.clone(),
                prose_family: early.font.prose_family.clone(),
                size_pt: 20.0,
                fallback_lang: None,
            });
        }
        if check == Check::FirstSize {
            // Only the core's phase holds the first frame back.
            early.window.inner_size = Some((640.0, 480.0));
            spec.size = Some((640, 480));
            early.first_frame_deadline = Duration::from_secs(20);
        }
        if check == Check::Opacity {
            early.window.opacity = 0.7;
            spec.opacity = 70;
        }
        if check == Check::RenderBackend {
            // Only the device holds the first frame back.
            early.first_frame_deadline = Duration::from_secs(20);
            // The platform's native backend (Vulkan on Linux, Metal on macOS).
            late_backend = RenderBackend::from_name(ned_platform::gpu::BACKENDS[0]);
        }
        // The core is starting until `init.lua`'s changes are in.
        let phase = if matches!(check, Check::FirstFont | Check::FirstSize | Check::RenderBackend) {
            CorePhase::Starting
        } else {
            CorePhase::Running
        };
        let commands = commands();
        let mut core = StandIn::new(publisher, lane, handle, commands, spec, late_font, phase);
        core.late_backend = late_backend;
        if check == Check::FrameFont {
            // Expose any frame drawn with shared metrics while the core is busy.
            core.layout_delay = Duration::from_millis(300);
        }
        if matches!(check, Check::FrameFont | Check::RenderBackend) {
            core.text = true;
            core.styles = Arc::new(text_scene(1, 1).styles());
        }
        let core = thread::spawn(move || core.run());
        let stats = ui
            .run(UiInit {
                input,
                snapshots,
                interrupt: Arc::new(InterruptState::default()),
                keyboard: KeyboardOpts::default(),
                early: Some(early),
                bare: false,
            })
            .expect("the UI runs");
        core.join().expect("the stand-in core ends");
        host_say(format!("exit {}", stats.frames));
    }

    struct StandIn {
        publisher: Publisher,
        lane: InputLane,
        handle: UiHandle,
        commands: Receiver<String>,
        late_font: Option<FontChange>,
        late_backend: Option<RenderBackend>,
        phase: CorePhase,
        styles: Arc<StyleTable>,
        metrics: Option<Arc<MetricsTable>>,
        size: (u32, u32),
        ime: ImeRequest,
        clipboard: Option<ClipboardClient>,
        input_seq: InputSeq,
        seq: u64,
        frames: u32,
        window: WindowSpec,
        /// The second frame's font size.
        own_size: Option<PointSize>,
        quick: Option<QuickSpec>,
        text: bool,
        picture: Option<ImageId>,
        frame_metrics: HashMap<FrameId, Arc<MetricsTable>>,
        layout_delay: Duration,
        held: Vec<(Instant, FrameId, Arc<MetricsTable>)>,
        /// Frame dimensions in physical pixels.
        sizes: HashMap<FrameId, (u32, u32)>,
        /// The row height of every metrics table the UI sent, by epoch.
        rows: HashMap<u64, u16>,
        raises: HashMap<u32, u32>,
        /// Only a window's focus report moves the core's focus.
        focus: u32,
        runtime: tokio::runtime::Runtime,
    }

    impl StandIn {
        fn new(
            publisher: Publisher,
            lane: InputLane,
            handle: UiHandle,
            commands: Receiver<String>,
            window: WindowSpec,
            late_font: Option<FontChange>,
            phase: CorePhase,
        ) -> StandIn {
            StandIn {
                publisher,
                lane,
                handle,
                commands,
                phase,
                late_font,
                late_backend: None,
                styles: Arc::new(StyleTable::default()),
                metrics: None,
                size: (1280, 800),
                ime: ImeRequest {
                    allowed: true,
                    purpose: ImePurpose::Normal,
                    area: Some(RectPx {
                        x: 80,
                        y: 40,
                        w: 8,
                        h: 20,
                    }),
                    ..ImeRequest::default()
                },
                clipboard: None,
                input_seq: InputSeq::ZERO,
                seq: 0,
                frames: 1,
                window,
                own_size: None,
                quick: None,
                text: false,
                picture: None,
                frame_metrics: HashMap::new(),
                layout_delay: Duration::ZERO,
                held: Vec::new(),
                sizes: HashMap::new(),
                rows: HashMap::new(),
                raises: HashMap::new(),
                focus: 1,
                runtime: tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build()
                    .expect("a runtime for clipboard reads"),
            }
        }

        fn run(mut self) {
            loop {
                let mut changed = self.receive();
                match self.command() {
                    Some(true) => changed = true,
                    Some(false) => {}
                    None => break,
                }
                if changed {
                    self.publish();
                }
                thread::sleep(Duration::from_millis(2));
            }
            self.handle.exit();
        }

        /// Returns whether the frame needs republishing.
        fn receive(&mut self) -> bool {
            let mut changed = false;
            while let Some(msg) = self.lane.try_recv() {
                match msg {
                    UiMsg::Metrics(table) => {
                        self.rows.insert(table.epoch, table.cell_h);
                        self.metrics = Some(table);
                        changed = true;
                    }
                    UiMsg::FrameMetrics { frame, table } => {
                        self.rows.insert(table.epoch, table.cell_h);
                        self.held.push((Instant::now() + self.layout_delay, frame, table));
                    }
                    UiMsg::Resize { frame, size_px, .. } => {
                        self.size = size_px;
                        self.sizes.insert(frame, size_px);
                        changed = true;
                    }
                    UiMsg::UiReady { .. } => {
                        if let Some(font) = self.late_font.take() {
                            // `startup.done` still has a frame laid out on the old font's metrics.
                            self.handle.set_font(font);
                            self.phase = CorePhase::Running;
                            changed = true;
                        }
                        if let Some(backend) = self.late_backend.take() {
                            // init.lua can switch devices between UiReady and startup.done.
                            self.handle.set_backend(backend);
                            self.phase = CorePhase::Running;
                            changed = true;
                        }
                        host_say("ready");
                    }
                    UiMsg::Clipboard(client) => {
                        self.clipboard = Some(client);
                        host_say("clipboard client");
                    }
                    UiMsg::GpuChanged {
                        backend,
                        adapter,
                        refused,
                    } => host_say(format!(
                        "gpu changed {} refused {refused:?} on {adapter}",
                        backend.name()
                    )),
                    UiMsg::Input(event) => self.input(event),
                    UiMsg::Note(text) => host_say(format!("note {text}")),
                    UiMsg::Lifecycle(LifecycleEvent::QuickTerminalLeft { .. }) => host_say("quick left"),
                    _ => {}
                }
            }
            let now = Instant::now();
            while let Some(at) = self.held.iter().position(|(due, ..)| *due <= now) {
                let (_, frame, table) = self.held.remove(at);
                self.frame_metrics.insert(frame, table);
                changed = true;
            }
            changed
        }

        fn input(&mut self, event: InputEvent) {
            if let Some(seq) = event.seq() {
                self.input_seq = seq;
            }
            match event {
                InputEvent::Focus { frame, focused } => {
                    // The stand-in's frames are numbered by their wire ids' low half.
                    let n = frame.to_wire() as u32;
                    if focused {
                        self.focus = n;
                    }
                    host_say(format!("focus {focused}"));
                    host_say(format!("frame-focus {n} {focused}"));
                }
                InputEvent::Preedit { text, cursor, .. } => host_say(format!("preedit {text:?} {cursor:?}")),
                InputEvent::Text { text, source, .. } => host_say(format!("text {source:?} {text:?}")),
                _ => {}
            }
        }

        /// `Some(true)` when the frame changed, `None` to end.
        fn command(&mut self) -> Option<bool> {
            let Ok(line) = self.commands.try_recv() else {
                return Some(false);
            };
            let (verb, rest) = line.split_once(' ').unwrap_or((line.as_str(), ""));
            match verb {
                "quit" => return None,
                "ime" => {
                    self.ime.allowed = rest != "off";
                    self.ime.purpose = if rest == "terminal" {
                        ImePurpose::Terminal
                    } else {
                        ImePurpose::Normal
                    };
                    return Some(true);
                }
                "read" => {
                    let selection = selection(rest);
                    let client = self.clipboard.clone().expect("the UI handed its client over");
                    let tries = clipboard_reads(|| self.runtime.block_on(client.read(selection)));
                    eprintln!("host: {} read(s) of the {rest} selection: {tries:?}", tries.len());
                    host_say(format!("read {rest} {:?}", tries.last().expect("one read")));
                }
                "write" => {
                    let (which, text) = rest.split_once(' ').unwrap_or((rest, ""));
                    let client = self.clipboard.clone().expect("the UI handed its client over");
                    client.write(selection(which), Arc::from(text), WriteOpts::default());
                    host_say(format!("wrote {which}"));
                }
                "frames" => {
                    self.frames = rest.parse().expect("a number of frames");
                    return Some(true);
                }
                "raise" => {
                    *self
                        .raises
                        .entry(rest.parse().expect("a frame number"))
                        .or_default() += 1;
                    host_say("raised");
                    return Some(true);
                }
                "core-focus" => host_say(format!("core-focus {}", self.focus)),
                "decorations" => {
                    self.window.decorations = rest == "on";
                    host_say("applied");
                    return Some(true);
                }
                "blur" => {
                    self.window.opacity = 80;
                    self.window.backdrop = match rest {
                        "on" if ned_platform::gui::blur::glass_offered() => ned_display::Backdrop::Glass,
                        "off" => ned_display::Backdrop::None,
                        _ => ned_display::Backdrop::Blur,
                    };
                    self.window.blur = ned_display::BlurRadius::new(if rest == "zero" { 0.0 } else { 24.0 });
                    host_say("applied");
                    return Some(true);
                }
                "quick" => {
                    let words: Vec<&str> = rest.split(' ').collect();
                    self.frames = words[0].parse().expect("a number of frames");
                    self.quick = Some(QuickSpec {
                        shown: words[1] == "shown",
                        edge: QuickEdge::from_name(words[2]).expect("an edge"),
                        size: words[3].parse().expect("a percentage"),
                        autohide: true,
                    });
                    host_say("applied");
                    return Some(true);
                }
                "quick-state" => {
                    let report = self.handle.window_report().expect("the UI answers");
                    let state = report.iter().find_map(|w| w.quick.clone());
                    host_say(match state {
                        Some((s, sliding, rects)) => {
                            let r = |r: ned_platform::gui::quick::Rect| {
                                format!("{} {} {} {}", r.x, r.y, r.w, r.h)
                            };
                            let (shown, hidden) = rects.unwrap_or_default();
                            format!(
                                "quick-state panel {} nonactivating {} spaces {} fullscreen {} level {} visible {} \
                                 key {} active {} sliding {sliding} frame {} shown {} hidden {}",
                                s.panel,
                                s.nonactivating,
                                s.all_spaces,
                                s.full_screen,
                                s.level,
                                s.visible,
                                s.key,
                                s.app_active,
                                r(s.frame),
                                r(shown),
                                r(hidden)
                            )
                        }
                        None => "quick-state none".to_owned(),
                    });
                }
                "opacity" => {
                    self.window.opacity = rest.parse().expect("a percentage");
                    host_say("applied");
                    return Some(true);
                }
                "picture" => {
                    // Use 16 MiB of pixels so a frame can arrive while the worker builds the texture.
                    let side = 2048u32;
                    let rgba: Vec<u8> = (0..side * side)
                        .flat_map(|i| [(i % 251) as u8, 0x60, 0xa0, 0xff])
                        .collect();
                    let id = ImageId(0x5eed);
                    let pixels = Pixels {
                        width: side,
                        height: side,
                        rgba: Arc::from(rgba),
                    };
                    ned_display::bank().put(id, Arc::new(pixels));
                    self.picture = Some(id);
                    host_say("applied");
                    return Some(true);
                }
                "pictured" => {
                    let report = self.handle.window_report().expect("the UI answers");
                    let first = report.first();
                    let images = first.map_or(0, |w| w.images);
                    let frames = first.map_or(0, |w| w.frames);
                    let making = first.map_or(0, |w| w.making);
                    host_say(format!("pictured {images} {frames} {making}"));
                }
                "blurred" => {
                    let report = self.handle.window_report().expect("the UI answers");
                    let asked = report.first().and_then(|w| w.blur).unwrap_or("nothing");
                    host_say(format!("blurred {asked}"));
                }
                "glassed" => {
                    let report = self.handle.window_report().expect("the UI answers");
                    let shown = match report.first().and_then(|w| w.glass) {
                        Some(true) => "yes",
                        Some(false) => "no",
                        None => "unknown",
                    };
                    host_say(format!("glassed {shown}"));
                }
                "fitted" => {
                    let report = self.handle.window_report().expect("the UI answers");
                    let fits: Vec<&str> = report
                        .iter()
                        .map(|w| match w.content_fits {
                            Some(true) => "yes",
                            Some(false) => "no",
                            None => "unknown",
                        })
                        .collect();
                    host_say(format!("fitted {}", fits.join(" ")));
                }
                "size" => {
                    let (w, h) = rest.split_once('x').expect("<width>x<height>");
                    self.window.size = Some((w.parse().expect("a width"), h.parse().expect("a height")));
                    self.phase = CorePhase::Running;
                    host_say("applied");
                    return Some(true);
                }
                "report" => {
                    let windows: Vec<String> = self
                        .handle
                        .window_report()
                        .expect("the UI answers")
                        .iter()
                        .map(|w| {
                            format!(
                                "maximized {} decorated {} size {}x{} remaximized {}",
                                w.maximized, w.decorated, w.size.0, w.size.1, w.remaximized
                            )
                        })
                        .collect();
                    host_say(format!("windows {}", windows.join(" | ")));
                }
                "backend" => {
                    let backend = RenderBackend::from_name(rest).expect("a backend");
                    self.handle.set_backend(backend);
                    host_say("applied");
                }
                "device" => {
                    let report = self.handle.window_report().expect("the UI answers");
                    let window = report.first().expect("a window");
                    let (asked, on) = window
                        .device
                        .as_ref()
                        .map_or(("none", "none"), |(asked, on)| (asked.name(), on.as_str()));
                    let first = window.first_frame_backend.map_or("none", RenderBackend::name);
                    host_say(format!(
                        "device {asked} {on} {first} {} {}",
                        window.devices, window.frames
                    ));
                }
                "own" => {
                    self.own_size = Some(PointSize::new(rest.parse().expect("a size in points")));
                }
                "drawn" => {
                    let report = self.handle.window_report().expect("the UI answers");
                    let drawn: Vec<String> = report
                        .iter()
                        .filter_map(|w| {
                            let (epoch, size) = w.first_drawn?;
                            Some(format!("{size}@{}", self.rows.get(&epoch)?))
                        })
                        .collect();
                    host_say(format!("drawn {}", drawn.join(" ")));
                }
                "first" => {
                    let report = self.handle.window_report().expect("the UI answers");
                    let window = report.first().expect("a window");
                    let laid_out = window
                        .first_frame_epoch
                        .map_or_else(|| "none".to_owned(), |epoch| epoch.to_string());
                    host_say(format!("first {laid_out} {}", window.font_epoch));
                }
                other => panic!("an unknown command: {other}"),
            }
            Some(false)
        }

        fn publish(&mut self) {
            let Some(metrics) = self.metrics.clone() else {
                return;
            };
            self.seq += 1;
            let frames = (1..=self.frames).map(|n| self.frame(n, &metrics)).collect();
            self.publisher.publish(Snapshot {
                seq: self.seq,
                input_seq: self.input_seq,
                routed_seq: self.input_seq,
                styles: Arc::clone(&self.styles),
                frames,
                status: CoreStatus {
                    phase: self.phase,
                    ..CoreStatus::default()
                },
                ..Snapshot::default()
            });
        }

        fn frame(&self, n: u32, metrics: &MetricsTable) -> FrameSnap {
            let id = FrameId::from_wire((1 << 32) | u64::from(n)).expect("a frame id");
            let metrics = self.frame_metrics.get(&id).map_or(metrics, |table| &**table);
            let size = self.sizes.get(&id).copied().unwrap_or(self.size);
            let window = WindowSpec {
                font_size: self.own_size.filter(|_| n == 2),
                quick: self.quick.filter(|_| n == 2),
                ..self.window.clone()
            };
            if self.text {
                let (cw, ch) = (u32::from(metrics.cell_w).max(1), u32::from(metrics.cell_h).max(1));
                let scene = text_scene(size.0 / cw, size.1 / ch);
                return FrameSnap {
                    id,
                    size_px: size,
                    window,
                    ime: self.ime,
                    metrics_epoch: metrics.epoch,
                    ..scene.frame(metrics, &scene.styles())
                };
            }
            let rows = size.1 / u32::from(metrics.cell_h).max(1);
            let echo_y = rows.saturating_sub(1) * u32::from(metrics.cell_h);
            let views = self
                .picture
                .filter(|_| n == 1)
                .map(|id| picture_view(id, (size.0, echo_y), metrics))
                .into_iter()
                .collect();
            FrameSnap {
                id,
                size_px: size,
                clear: Rgba::rgb(0x18, 0x18, 0x18),
                title: Arc::from(format!("ned smoke host {n}")),
                views,
                dividers: Default::default(),
                echo: Arc::new(EchoSnap {
                    rect: RectPx {
                        x: 0,
                        y: i32::try_from(echo_y).unwrap_or(0),
                        w: size.0,
                        h: u32::from(metrics.cell_h),
                    },
                    rows: Vec::new(),
                    prompt: None,
                    over: None,
                }),
                floats: Vec::new(),
                ime: self.ime,
                divider: StyleId::DEFAULT,
                vc_bar_width: 2,
                minimize: 0,
                raise: self.raises.get(&n).copied().unwrap_or(0),
                activation: None,
                window,
                spinner: None,
                metrics_epoch: metrics.epoch,
                mode_line: None,
            }
        }
    }

    fn picture_view(id: ImageId, (w, h): (u32, u32), metrics: &MetricsTable) -> Arc<ViewSnap> {
        let rect = RectPx { x: 0, y: 0, w, h };
        Arc::new(ViewSnap {
            id: ViewId::from_wire((1 << 32) | 1).expect("a view id"),
            geom: ViewGeom {
                rect,
                cell_w: metrics.cell_w,
                cell_h: metrics.cell_h,
                ..ViewGeom::default()
            },
            selected: true,
            content: ViewContent::Text(TextView {
                buffer: BufferId::from_wire((1 << 32) | 1).expect("a buffer id"),
                version: Version(1),
                rows: Vec::new(),
                top_px: 0,
                cursors: Default::default(),
                images: vec![Image {
                    id,
                    rect,
                    fit: ImageFit::Contain,
                }],
            }),
            header: None,
            mode_line: None,
        })
    }

    fn text_scene(cols: u32, rows: u32) -> Scene {
        let lines = [
            "$ ned -c --class com.local.quake \\",
            "    --set font.size=14 --terminal",
            "",
            "-- init.lua",
            "ned.option.set(\"font.size\", 14,",
            "  { frame = ned.frame.current() })",
        ];
        let text_rows: Vec<serde_json::Value> = lines
            .iter()
            .map(|line| serde_json::json!({ "runs": [{ "text": line }] }))
            .collect();
        let scene = serde_json::json!({
            "cols": cols, "rows": rows, "clear": "#181818",
            "styles": [{ "fg": "#c8c8d5" }, { "fg": "#181818", "bg": "#c8c8d5" }],
            "views": [{ "rect": [0, 0, cols, rows.saturating_sub(1)], "rows": text_rows,
                        "mode_line": { "runs": [{ "text": " init.lua  font.size", "style": 1 }] } }],
            "echo": { "rows": [{ "runs": [{ "text": "ned" }] }] },
        });
        Scene::parse(&scene.to_string()).expect("a valid scene")
    }

    fn selection(name: &str) -> ClipSelection {
        match name {
            "primary" => ClipSelection::Primary,
            _ => ClipSelection::Clipboard,
        }
    }
}

/// Injects composition and commit directly over the Wayland `zwp_input_method_v2` protocol.
mod input_method {
    use super::*;

    use ned_platform::test_tools::LocalStream as UnixStream;
    use std::io::{ErrorKind, Read};

    const DISPLAY: u32 = 1;
    const REGISTRY: u32 = 2;
    const SYNC: u32 = 3;
    const SEAT: u32 = 4;
    const MANAGER: u32 = 5;
    const METHOD: u32 = 6;

    enum Arg<'a> {
        Uint(u32),
        Int(i32),
        Str(&'a str),
    }

    struct Wire {
        stream: UnixStream,
        input: Vec<u8>,
    }

    impl Wire {
        fn connect() -> Wire {
            let runtime = std::env::var_os("XDG_RUNTIME_DIR").expect("a runtime directory");
            let display = std::env::var_os("WAYLAND_DISPLAY").expect("a Wayland display");
            let stream =
                UnixStream::connect(Path::new(&runtime).join(display)).expect("the compositor answers");
            stream
                .set_read_timeout(Some(Duration::from_millis(20)))
                .expect("a read timeout");
            Wire {
                stream,
                input: Vec::new(),
            }
        }

        fn request(&mut self, object: u32, opcode: u16, args: &[Arg<'_>]) {
            let mut body = Vec::new();
            for arg in args {
                match arg {
                    Arg::Uint(v) => body.extend(v.to_ne_bytes()),
                    Arg::Int(v) => body.extend(v.to_ne_bytes()),
                    Arg::Str(s) => {
                        let len = u32::try_from(s.len() + 1).expect("a short string");
                        body.extend(len.to_ne_bytes());
                        body.extend(s.as_bytes());
                        body.push(0);
                        while body.len() % 4 != 0 {
                            body.push(0);
                        }
                    }
                }
            }
            let size = u32::try_from(8 + body.len()).expect("a short message");
            let mut message = Vec::with_capacity(size as usize);
            message.extend(object.to_ne_bytes());
            message.extend(((size << 16) | u32::from(opcode)).to_ne_bytes());
            message.extend(body);
            self.stream.write_all(&message).expect("the compositor listens");
        }

        fn event(&mut self) -> Option<(u32, u16, Vec<u8>)> {
            loop {
                if self.input.len() >= 8 {
                    let object = u32::from_ne_bytes(self.input[0..4].try_into().expect("4 bytes"));
                    let word = u32::from_ne_bytes(self.input[4..8].try_into().expect("4 bytes"));
                    let (size, opcode) = ((word >> 16) as usize, (word & 0xffff) as u16);
                    if self.input.len() >= size {
                        let body = self.input[8..size].to_vec();
                        self.input.drain(..size);
                        return Some((object, opcode, body));
                    }
                }
                let mut buf = [0_u8; 4096];
                match self.stream.read(&mut buf) {
                    Ok(0) => panic!("the compositor closed the connection"),
                    Ok(n) => self.input.extend_from_slice(&buf[..n]),
                    Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                        return None;
                    }
                    Err(err) => panic!("reading from the compositor: {err}"),
                }
            }
        }
    }

    fn uint(body: &[u8], at: usize) -> u32 {
        u32::from_ne_bytes(body[at..at + 4].try_into().expect("4 bytes"))
    }

    fn string(body: &[u8], at: usize) -> (String, usize) {
        let len = uint(body, at) as usize;
        let text = String::from_utf8_lossy(&body[at + 4..at + 4 + len.saturating_sub(1)]).into_owned();
        (text, at + 4 + len.div_ceil(4) * 4)
    }

    /// Activation and purpose take effect together on the input method's `done` event.
    #[derive(Default)]
    struct State {
        active: bool,
        purpose: u32,
        pending_active: Option<bool>,
        pending_purpose: Option<u32>,
        /// The `done` events so far: the serial of a commit.
        serial: u32,
    }

    pub fn run() {
        let mut wire = Wire::connect();
        wire.request(DISPLAY, 1, &[Arg::Uint(REGISTRY)]);
        wire.request(DISPLAY, 0, &[Arg::Uint(SYNC)]);
        let (mut seat, mut manager) = (None, None);
        loop {
            let Some((object, opcode, body)) = wire.event() else {
                continue;
            };
            match (object, opcode) {
                (REGISTRY, 0) => {
                    let name = uint(&body, 0);
                    let (interface, _) = string(&body, 4);
                    match interface.as_str() {
                        "wl_seat" if seat.is_none() => seat = Some(name),
                        "zwp_input_method_manager_v2" => manager = Some(name),
                        _ => {}
                    }
                }
                (SYNC, 0) => break,
                (DISPLAY, 0) => panic!("a protocol error: {}", string(&body, 8).0),
                _ => {}
            }
        }
        let seat = seat.expect("the compositor has a seat");
        let manager = manager.expect("the compositor offers zwp_input_method_manager_v2");
        wire.request(
            REGISTRY,
            0,
            &[
                Arg::Uint(seat),
                Arg::Str("wl_seat"),
                Arg::Uint(1),
                Arg::Uint(SEAT),
            ],
        );
        wire.request(
            REGISTRY,
            0,
            &[
                Arg::Uint(manager),
                Arg::Str("zwp_input_method_manager_v2"),
                Arg::Uint(1),
                Arg::Uint(MANAGER),
            ],
        );
        wire.request(MANAGER, 0, &[Arg::Uint(SEAT), Arg::Uint(METHOD)]);
        host_say("bound");
        let commands = commands();
        let mut state = State::default();
        loop {
            while let Some((object, opcode, body)) = wire.event() {
                if object == DISPLAY && opcode == 0 {
                    panic!("a protocol error: {}", string(&body, 8).0);
                }
                if object == METHOD {
                    method_event(&mut state, opcode, &body);
                }
            }
            match commands.try_recv() {
                Ok(line) => {
                    let (verb, text) = line.split_once(' ').unwrap_or((line.as_str(), ""));
                    match verb {
                        "quit" => return,
                        "preedit" => {
                            let end = i32::try_from(text.len()).expect("a short text");
                            wire.request(METHOD, 1, &[Arg::Str(text), Arg::Int(end), Arg::Int(end)]);
                        }
                        "commit" => wire.request(METHOD, 0, &[Arg::Str(text)]),
                        other => panic!("an unknown command: {other}"),
                    }
                    wire.request(METHOD, 3, &[Arg::Uint(state.serial)]);
                    host_say("sent");
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => return,
            }
        }
    }

    fn method_event(state: &mut State, opcode: u16, body: &[u8]) {
        match opcode {
            0 => state.pending_active = Some(true),
            1 => state.pending_active = Some(false),
            4 => state.pending_purpose = Some(uint(body, 4)),
            5 => {
                state.serial += 1;
                let (was_active, was_purpose) = (state.active, state.purpose);
                if let Some(active) = state.pending_active.take() {
                    state.active = active;
                }
                if let Some(purpose) = state.pending_purpose.take() {
                    state.purpose = purpose;
                }
                if state.active != was_active || (state.active && state.purpose != was_purpose) {
                    if state.active {
                        host_say(format!("active purpose {}", state.purpose));
                    } else {
                        host_say("inactive");
                    }
                }
            }
            6 => panic!("the compositor has another input method"),
            _ => {}
        }
    }
}

fn commands() -> Receiver<String> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in std::io::stdin().lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                return;
            }
        }
    });
    rx
}

fn host_say(line: impl std::fmt::Display) {
    println!("{SAID}{line}");
}
