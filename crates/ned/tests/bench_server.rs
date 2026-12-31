// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! B48 times `ned -c FILE` against a running server. Sway maps the new window on
//! its first commit, so a focus repaint of the old window cannot count. Windows
//! has no mapping event, so use the server's `window-shown` probe.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod support;

use std::fs;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use ned_base::budget::bench_report;
use ned_platform::test_tools::LocalStream;
use serde_json::Value;
use support::{Gui, ON_THE_DESKTOP, Private, Sway, bench_missing, percentile};

const WINDOWS: usize = 8;
const LIMIT: Duration = Duration::from_secs(10);
const START: Duration = Duration::from_secs(30);

fn swaymsg(sway: &Sway, private: &Private, ipc: &Path) -> Command {
    let mut cmd = Command::new("swaymsg");
    sway.client(private, &mut cmd);
    cmd.arg("-s").arg(ipc);
    cmd
}

const SUBSCRIBE: u32 = 2;

/// i3 IPC uses native byte order for both the payload length and the message type.
fn send(stream: &mut LocalStream, kind: u32, payload: &[u8]) -> io::Result<()> {
    let len = u32::try_from(payload.len()).map_err(io::Error::other)?;
    let mut message = b"i3-ipc".to_vec();
    message.extend_from_slice(&len.to_ne_bytes());
    message.extend_from_slice(&kind.to_ne_bytes());
    message.extend_from_slice(payload);
    stream.write_all(&message)
}

fn receive(stream: &mut LocalStream) -> io::Result<Value> {
    let mut header = [0_u8; 14];
    stream.read_exact(&mut header)?;
    if &header[..6] != b"i3-ipc" {
        return Err(io::Error::other("not an IPC message"));
    }
    let len = u32::from_ne_bytes([header[6], header[7], header[8], header[9]]);
    let mut payload = vec![0_u8; usize::try_from(len).map_err(io::Error::other)?];
    stream.read_exact(&mut payload)?;
    serde_json::from_slice(&payload).map_err(io::Error::other)
}

struct Events {
    stream: LocalStream,
    events: Receiver<(Instant, Value)>,
}

impl Events {
    /// Wait for the subscription reply to avoid missing the first event.
    fn subscribe(ipc: &Path) -> io::Result<Events> {
        let mut stream = LocalStream::connect(ipc)?;
        stream.set_read_timeout(Some(LIMIT))?;
        send(&mut stream, SUBSCRIBE, br#"["window"]"#)?;
        let answer = receive(&mut stream)?;
        if answer["success"] != Value::Bool(true) {
            return Err(io::Error::other(format!(
                "sway refused the subscription: {answer}"
            )));
        }
        stream.set_read_timeout(None)?;
        let mut reader = stream.try_clone()?;
        let (sent, events) = mpsc::channel();
        thread::Builder::new().name("b48-events".into()).spawn(move || {
            while let Ok(event) = receive(&mut reader) {
                if sent.send((Instant::now(), event)).is_err() {
                    break;
                }
            }
        })?;
        Ok(Events { stream, events })
    }

    fn wait(&self, change: &str, id: Option<u64>) -> Option<(Instant, u64)> {
        let deadline = Instant::now() + LIMIT;
        loop {
            let left = deadline.checked_duration_since(Instant::now())?;
            let (at, event) = self.events.recv_timeout(left).ok()?;
            let container = event["container"]["id"].as_u64();
            if event["change"] == change && (id.is_none() || container == id) {
                return Some((at, container?));
            }
        }
    }
}

impl Drop for Events {
    fn drop(&mut self) {
        // Wake the reader blocked on the cloned socket.
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

fn close(sway: &Sway, private: &Private, ipc: &Path, events: &Events, id: u64) {
    let killed = swaymsg(sway, private, ipc)
        .arg(format!("[con_id={id}] kill"))
        .stdout(Stdio::null())
        .status()
        .expect("swaymsg runs");
    assert!(killed.success(), "window {id} closes");
    assert!(events.wait("close", Some(id)).is_some(), "window {id} went");
}

fn answers(cli: &Path, sway: &Sway, private: &Private) -> bool {
    let mut call = Command::new(cli);
    sway.client(private, &mut call);
    call.args(["call", "server.info", "{}"])
        .current_dir(private.project())
        .stdin(Stdio::null());
    support::output_within(&mut call, LIMIT).is_ok_and(|out| out.status.success())
}

fn client_ends(client: &mut std::process::Child) -> std::process::ExitStatus {
    support::wait_or_kill(client, LIMIT)
        .expect("ned -c is waited for")
        .unwrap_or_else(|| panic!("ned -c still ran after {} s", LIMIT.as_secs()))
}

/// Let the server finish tearing down the previous window before the next sample.
const BETWEEN_SAMPLES: Duration = Duration::from_millis(200);

#[test]
#[ignore = "bench: needs sway; run by `cargo xtask bench --report B48`"]
fn b48_window_from_a_running_server() {
    if let Some(tool) = bench_missing() {
        eprintln!("bench b48: not measured: no {tool}");
        return;
    }
    let cli = support::cli();
    let private = Private::new("b48").expect("a private directory");
    private.with_area_keys().expect("settings.toml is written");
    private
        .without_exit_confirmation()
        .expect("settings.toml is written");
    let file = private
        .file("notes.txt", "a window from a running server\n")
        .expect("a file");
    let sway = Sway::start(&private).expect("a private sway");
    if ON_THE_DESKTOP {
        on_the_desktop(&cli, &sway, &private, &file);
        return;
    }
    let ipc = sway.ipc_socket().expect("sway's IPC");
    let events = Events::subscribe(&ipc).expect("sway's window events");
    let mut gui = Gui::start(&sway, &private, &[], &[]).expect("ned-editor starts");
    let (_, first) = events.wait("new", None).expect("ned-editor's first window maps");
    let deadline = Instant::now() + START;
    while !answers(&cli, &sway, &private) {
        assert!(Instant::now() < deadline, "the server's socket answers");
        thread::sleep(Duration::from_millis(50));
    }
    let mut samples = Vec::with_capacity(WINDOWS);
    for _ in 0..WINDOWS {
        let mut ned = Command::new(&cli);
        sway.client(&private, &mut ned);
        ned.args(["-c"])
            .arg(&file)
            .current_dir(private.project())
            .stdin(Stdio::null());
        let start = Instant::now();
        let mut client = ned.spawn().expect("ned -c runs");
        let (mapped, window) = events.wait("new", None).expect("the new window maps");
        samples.push(mapped.duration_since(start).as_secs_f64() * 1e3);
        let status = client_ends(&mut client);
        assert!(status.success(), "ned -c opens a window: {status}");
        close(&sway, &private, &ipc, &events, window);
        thread::sleep(BETWEEN_SAMPLES);
    }
    bench_report("B48", "window_first_present", percentile(&samples, 50.0), "ms");
    close(&sway, &private, &ipc, &events, first);
    let _ = gui.wait_exit(Duration::from_secs(10));
    let _ = fs::remove_file(&file);
}

fn on_the_desktop(cli: &Path, sway: &Sway, private: &Private, file: &Path) {
    let shown = |gui: &Gui| {
        gui.probe()
            .iter()
            .filter(|l| l.starts_with("window-shown "))
            .count()
    };
    let mut gui = Gui::start(sway, private, &[], &[]).expect("ned-editor starts");
    gui.wait_for(START, |l| l.iter().any(|l| l.starts_with("window-shown ")))
        .expect("ned-editor's first window shows");
    let deadline = Instant::now() + START;
    while !answers(cli, sway, private) {
        assert!(Instant::now() < deadline, "the server's socket answers");
        thread::sleep(Duration::from_millis(50));
    }
    let mut samples = Vec::with_capacity(WINDOWS);
    for _ in 0..WINDOWS {
        let before = shown(&gui);
        let mut ned = Command::new(cli);
        sway.client(private, &mut ned);
        ned.args(["-c"])
            .arg(file)
            .current_dir(private.project())
            .stdin(Stdio::null());
        let start = Instant::now();
        let mut client = ned.spawn().expect("ned -c runs");
        while shown(&gui) == before {
            assert!(start.elapsed() < LIMIT, "the new window shows");
            thread::sleep(Duration::from_millis(1));
        }
        samples.push(start.elapsed().as_secs_f64() * 1e3);
        let status = client_ends(&mut client);
        assert!(status.success(), "ned -c opens a window: {status}");
        thread::sleep(BETWEEN_SAMPLES);
    }
    bench_report("B48", "window_first_present", percentile(&samples, 50.0), "ms");
    gui.kill().expect("the server ends");
}
