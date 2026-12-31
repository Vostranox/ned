// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Window timings and syscall audits for GUI benchmarks and smoke tests.
//! Presentation counts when the renderer reports `Shown`, independently of scanout.
//! `frame` and `window-shown` timestamps are microseconds since process start.
//! `key-carried` means a later frame supplied the missing scanout time.
//! Audit the UI from its first frame and the core from `startup.done`.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{self, LineWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ned_base::budget::{self, SpanId, StageTimes};
use ned_base::{InputSeq, Role, spawn_named};
use ned_display::{InputEvent, InputSender, KeyInput, Snapshot, Subscriber, UiMsg, ViewContent};
use ned_platform::audit::{self, Audit};
use ned_ui::UiHandle;

#[derive(Debug, Default)]
struct Seen {
    /// Pending keys timed on both `Instant` and the stage clock (`budget::monotonic_us`).
    keys: VecDeque<(InputSeq, Instant, u64)>,
    /// The stage times of the snapshot the next frame shows, and when the UI took it.
    shown_times: (StageTimes, u64),
    /// The UI's steps of the frame being drawn: prepare, acquire, submit, present (µs).
    steps: [u64; 4],
    interrupt: Option<(u64, Instant)>,
    /// Input and interrupt sequences in the snapshot the next frame will show.
    shown: (InputSeq, Option<u64>),
    frames: u64,
    echo: String,
}

struct Probes {
    start: Instant,
    seen: Mutex<Seen>,
    lines: Mutex<Option<mpsc::Sender<String>>>,
    writer: Mutex<Option<JoinHandle<()>>>,
    write_error: Arc<Mutex<Option<io::Error>>>,
    audits: Mutex<Vec<Audit>>,
    audit_ui: bool,
}

static PROBES: OnceLock<Probes> = OnceLock::new();

/// Fail the run if missing probe lines would invalidate the measurements.
pub const LINES_LOST: u8 = 3;

const CORE_FAILS: &str = "NED_PROBE_CORE_FAILS";

fn audited(thread: &str) -> bool {
    std::env::var("NED_SYSCALL_AUDIT").is_ok_and(|v| v.split(',').any(|t| t.trim() == thread))
}

pub fn install(start: Instant) {
    let Some(path) = std::env::var_os("NED_PROBE").map(PathBuf::from) else {
        return;
    };
    let file = match File::create(&path) {
        Ok(file) => file,
        Err(err) => {
            tracing::error!(target: "ned", "cannot write the probe file {}: {err}", path.display());
            return;
        }
    };
    let (lines, rx) = mpsc::channel::<String>();
    let write_error = Arc::new(Mutex::new(None));
    let failed = Arc::clone(&write_error);
    let writer = spawn_named("ned-probe".to_owned(), Role::Io, move || {
        if let Err(err) = write_lines(&rx, file) {
            *failed.lock().unwrap_or_else(PoisonError::into_inner) = Some(err);
        }
    });
    let writer = match writer {
        Ok(writer) => writer,
        Err(err) => {
            tracing::error!(target: "ned", "cannot start the probe writer: {err}");
            return;
        }
    };
    let probes = Probes {
        start,
        seen: Mutex::new(Seen::default()),
        lines: Mutex::new(Some(lines)),
        writer: Mutex::new(Some(writer)),
        write_error,
        audits: Mutex::new(Vec::new()),
        audit_ui: audited("ui"),
    };
    if PROBES.set(probes).is_ok() {
        budget::observe(SpanId::UiPresented, Box::new(|_| presented()));
        ned_ui::on_window_shown(window_shown);
        for (step, id) in [
            SpanId::UiPrepare,
            SpanId::UiAcquire,
            SpanId::UiSubmit,
            SpanId::UiPresent,
        ]
        .into_iter()
        .enumerate()
        {
            budget::observe(id, Box::new(move |took| stepped(step, took)));
        }
        budget::observe(
            SpanId::KeyToScanout,
            Box::new(|took| note(format!("key-to-scanout {}", took.as_micros()))),
        );
        budget::observe(
            SpanId::UiScanout,
            Box::new(|took| note(format!("present-to-scanout {}", took.as_micros()))),
        );
        budget::observe(SpanId::KeyCarried, Box::new(|_| note("key-carried")));
        budget::observe(
            SpanId::UiShownGap,
            Box::new(|took| note(format!("shown-gap {}", took.as_micros()))),
        );
    }
}

fn write_lines(lines: &mpsc::Receiver<String>, out: impl Write) -> io::Result<()> {
    let mut out = LineWriter::new(out);
    for line in lines {
        writeln!(out, "{line}")?;
    }
    out.flush()
}

pub fn installed() -> bool {
    probes().is_some()
}

fn stepped(step: usize, took: std::time::Duration) {
    let Some(probes) = probes() else { return };
    let mut seen = probes.seen.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(slot) = seen.steps.get_mut(step) {
        *slot = u64::try_from(took.as_micros()).unwrap_or(u64::MAX);
    }
}

fn probes() -> Option<&'static Probes> {
    PROBES.get()
}

pub fn note(line: impl Into<String>) {
    let Some(probes) = probes() else { return };
    if let Some(lines) = &*probes.lines.lock().unwrap_or_else(PoisonError::into_inner) {
        // The writer may already have stopped on a write error.
        let _ = lines.send(line.into());
    }
}

/// Drains the queue and drops later lines. Returns `false` on an incomplete probe file.
pub fn finish() -> bool {
    let Some(probes) = probes() else { return true };
    drop(probes.lines.lock().unwrap_or_else(PoisonError::into_inner).take());
    let writer = probes
        .writer
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    let mut complete = true;
    if let Some(writer) = writer
        && writer.join().is_err()
    {
        eprintln!("ned-editor: the probe writer failed");
        complete = false;
    }
    if let Some(err) = probes
        .write_error
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
    {
        eprintln!("ned-editor: cannot write the probe file, which lacks lines: {err}");
        complete = false;
    }
    complete
}

pub fn exit_status(status: ExitCode, complete: bool) -> ExitCode {
    if !complete && status == ExitCode::SUCCESS {
        return ExitCode::from(LINES_LOST);
    }
    status
}

fn since_start(at: Instant) -> u128 {
    probes().map_or(0, |p| at.saturating_duration_since(p.start).as_micros())
}

pub fn tap_input(sender: InputSender) -> InputSender {
    if probes().is_none() {
        return sender;
    }
    sender.tapped(Arc::new(|msg: &UiMsg| {
        let UiMsg::Input(InputEvent::Key { seq, interrupt, .. }) = msg else {
            return;
        };
        let Some(probes) = probes() else { return };
        let now = Instant::now();
        let mut seen = probes.seen.lock().unwrap_or_else(PoisonError::into_inner);
        seen.keys.push_back((*seq, now, budget::monotonic_us()));
        if let Some(interrupt) = interrupt {
            seen.interrupt = Some((*interrupt, now));
        }
    }))
}

pub fn tap_snapshots(snapshots: Subscriber) -> Subscriber {
    if probes().is_none() {
        return snapshots;
    }
    snapshots.tapped(Box::new(|snapshot: &Snapshot| {
        let Some(probes) = probes() else { return };
        let interrupt = snapshot.status.interrupt.as_ref().map(|i| i.seq);
        let echo = echo_text(snapshot);
        let mut seen = probes.seen.lock().unwrap_or_else(PoisonError::into_inner);
        seen.shown = (snapshot.input_seq, interrupt);
        seen.shown_times = (snapshot.times, budget::monotonic_us());
        if seen.echo != echo {
            note(format!("echo {echo}"));
            seen.echo = echo;
        }
    }))
}

fn echo_text(snapshot: &Snapshot) -> String {
    let mut rows = Vec::new();
    for frame in &snapshot.frames {
        rows.extend(frame.echo.rows.iter().map(|row| row.text.trim_end()));
        if let Some(prompt) = &frame.echo.prompt
            && let ViewContent::Text(view) = &prompt.content
        {
            rows.extend(view.rows.iter().map(|row| row.text.trim_end()));
        }
    }
    rows.retain(|row| !row.is_empty());
    rows.join(" ")
}

fn presented() {
    let Some(probes) = probes() else { return };
    let now = Instant::now();
    let mut lines = Vec::new();
    let first = {
        let mut seen = probes.seen.lock().unwrap_or_else(PoisonError::into_inner);
        seen.frames += 1;
        lines.push(format!("frame {} {}", seen.frames, since_start(now)));
        let (input, interrupt) = seen.shown;
        let presented_us = budget::monotonic_us();
        while seen.keys.front().is_some_and(|(seq, _, _)| *seq <= input) {
            if let Some((_, sent, sent_us)) = seen.keys.pop_front() {
                lines.push(format!(
                    "key-to-present {}",
                    now.saturating_duration_since(sent).as_micros()
                ));
                lines.push(key_path(sent_us, seen.shown_times, seen.steps, presented_us));
            }
        }
        if let (Some((fired, sent)), Some(shown)) = (seen.interrupt, interrupt)
            && shown >= fired
        {
            seen.interrupt = None;
            lines.push(format!(
                "cg-visible {}",
                now.saturating_duration_since(sent).as_micros()
            ));
        }
        seen.frames == 1
    };
    if first {
        lines.push(format!("first-frame {:.1}", since_start(now) as f64 / 1e3));
        if probes.audit_ui {
            audit_this_thread("ui");
        }
    }
    for line in lines {
        note(line);
    }
}

fn window_shown(millihertz: Option<u32>) {
    note(format!("window-shown {}", since_start(Instant::now())));
    if let Some(rate) = millihertz {
        note(format!("display-millihertz {rate}"));
    }
}

/// Untimed stages count as zero.
fn key_path(sent: u64, (times, taken): (StageTimes, u64), steps: [u64; 4], presented: u64) -> String {
    let since = |from: u64, to: u64| {
        if from == 0 || to == 0 {
            0
        } else {
            to.saturating_sub(from)
        }
    };
    let cmd_done = if times.cmd_done == 0 {
        times.core_start
    } else {
        times.cmd_done
    };
    let drawing: u64 = steps.iter().sum();
    let ui_wait = presented.saturating_sub(taken).saturating_sub(drawing);
    let way = [
        since(sent, times.core_start),
        since(times.core_start, cmd_done),
        since(cmd_done, times.built),
        since(times.built, times.published),
        since(times.published, taken),
        ui_wait,
        steps[0],
        steps[1],
        steps[2],
        steps[3],
    ];
    let way: Vec<String> = way.iter().map(u64::to_string).collect();
    format!("key-path {}", way.join(" "))
}

pub fn core_starting() {
    if std::env::var_os(CORE_FAILS).is_some() {
        panic!("{CORE_FAILS}: the core thread fails as it starts");
    }
}

pub fn startup_done(elapsed_ms: f64) {
    note(format!("startup-done {elapsed_ms:.1}"));
    if audited("core") {
        audit_this_thread("core");
    }
}

fn audit_this_thread(what: &str) {
    let me = audit::current_tid();
    match Audit::install(Arc::new(move |tid| tid == me)) {
        Ok(audit) => {
            if let Some(probes) = probes() {
                probes
                    .audits
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(audit);
            }
            note(format!("audit-installed {what}"));
        }
        Err(err) => tracing::error!(target: "ned", "cannot audit the {what} thread: {err}"),
    }
}

pub fn audits_clean() -> bool {
    let Some(probes) = probes() else { return true };
    let audits = probes
        .audits
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let mut clean = true;
    for audit in &audits {
        for violation in audit.violations() {
            clean = false;
            eprintln!("ned-editor: syscall audit: {violation}");
            note(format!(
                "audit {}({}) on {}",
                violation.syscall, violation.detail, violation.thread
            ));
        }
        if audit.omitted() > 0 {
            eprintln!("ned-editor: syscall audit: {} more not kept", audit.omitted());
        }
    }
    clean
}

/// Match the virtual keyboard's default pace.
const KEY_PACE: Duration = Duration::from_millis(30);

const KEY_POLL: Duration = Duration::from_millis(2);

/// Only lines appended to `NED_PROBE_KEYS` after the feed starts are typed.
/// An `ok` in `.ack` confirms the keys were sent to the UI. Drawing can happen later.
pub fn feed_keys(ui: &UiHandle) {
    let Some(path) = std::env::var_os("NED_PROBE_KEYS").map(PathBuf::from) else {
        return;
    };
    let ui = ui.clone();
    let spawned = spawn_named("ned-probe-keys".to_owned(), Role::Io, move || {
        if let Err(err) = serve_keys(&ui, &path) {
            tracing::error!(target: "ned", "the key feed {} failed: {err}", path.display());
        }
    });
    if let Err(err) = spawned {
        tracing::error!(target: "ned", "cannot start the key feed: {err}");
    }
}

fn serve_keys(ui: &UiHandle, path: &Path) -> io::Result<()> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::End(0))?;
    let mut ack_path = path.as_os_str().to_owned();
    ack_path.push(".ack");
    let mut acks = OpenOptions::new().create(true).append(true).open(ack_path)?;
    let mut pace = KEY_PACE;
    let mut pending = Vec::new();
    let mut buf = [0_u8; 4096];
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            std::thread::sleep(KEY_POLL);
            continue;
        }
        pending.extend_from_slice(&buf[..read]);
        while let Some(end) = pending.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = pending.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end_matches(['\n', '\r']);
            let (id, rest) = line.split_once(' ').unwrap_or((line, ""));
            let (command, arg) = rest.split_once(' ').unwrap_or((rest, ""));
            let keys = match command {
                "keys" => KeyInput::try_spec(arg).map_err(|err| err.to_string()),
                "type" => typed(arg),
                "pace" => arg
                    .parse()
                    .map(|ms| {
                        pace = Duration::from_millis(ms);
                        Vec::new()
                    })
                    .map_err(|_| format!("pace `{arg}` is not milliseconds")),
                "quit" => return Ok(()),
                other => Err(format!("unknown command `{other}`")),
            };
            match keys {
                Ok(keys) => {
                    for key in keys {
                        ui.test_key(key);
                        std::thread::sleep(pace);
                    }
                    writeln!(acks, "{id} ok")?;
                }
                Err(why) => writeln!(acks, "{id} error {why}")?,
            }
        }
    }
}

fn typed(text: &str) -> Result<Vec<KeyInput>, String> {
    text.chars()
        .map(|c| {
            let spec = if c == ' ' { "SPC".to_owned() } else { c.to_string() };
            KeyInput::try_spec(&spec)
                .ok()
                .and_then(|presses| presses.into_iter().next())
                .ok_or_else(|| format!("cannot type `{c}`"))
        })
        .collect()
}
