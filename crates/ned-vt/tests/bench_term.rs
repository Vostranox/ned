// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a bench stops at its first broken expectation")]

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use std::{fs, thread};

use ned_base::budget::bench_report;
use ned_platform::mem::resident_bytes;
use ned_vt::{
    Compression, CompressionPacer, Effects, PAGE_ROWS, RenderBackend, SharedModes, TermConfig, TermSize,
    TerminalBackend, VtFrame, VtRenderState, VtTerminal,
};
use parking_lot::FairMutex;

/// The PTY actor's slice.
const SLICE: usize = 16 << 10;

struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }
}

fn log_lines(lines: usize) -> Vec<u8> {
    let mut rng = Lcg(0x5eed);
    let words = [
        "error",
        "warning",
        "compiling",
        "src/main.rs:12:5",
        "ok",
        "test",
        "fn",
        "=>",
        "0x7f3a",
    ];
    let mut out = Vec::with_capacity(lines * 90);
    for n in 0..lines {
        let coloured = rng.next() % 10 < 3;
        if coloured {
            out.extend_from_slice(format!("\x1b[{}m", 31 + rng.next() % 6).as_bytes());
        }
        let mut len = 0;
        let target = 20 + (rng.next() % 140) as usize;
        let line = format!("{n:>7} ");
        out.extend_from_slice(line.as_bytes());
        len += line.len();
        while len < target {
            let word = words[(rng.next() % words.len() as u64) as usize];
            out.extend_from_slice(word.as_bytes());
            out.push(b' ');
            len += word.len() + 1;
        }
        if coloured {
            out.extend_from_slice(b"\x1b[0m");
        }
        out.extend_from_slice(b"\r\n");
    }
    out
}

fn tui_frame(frame: usize) -> Vec<u8> {
    let mut out = b"\x1b[?2026h\x1b[H".to_vec();
    for row in 0..48 {
        let bg = 30 + (frame + row) % 40;
        let text = format!("row {row} frame {frame} │ ✔ ❯ 日本 👍🏽");
        out.extend_from_slice(
            format!(
                "\x1b[{};1H\x1b[48;2;{bg};{bg};{bg}m\x1b[38;2;200;200;213m{text:<148}\x1b[0m",
                row + 1
            )
            .as_bytes(),
        );
    }
    out.extend_from_slice(b"\x1b[?2026l");
    out
}

fn code_frames(frames: usize) -> Vec<Vec<u8>> {
    const COLOURS: [(u8, u8, u8); 12] = [
        (0xcc, 0x78, 0x32),
        (0x6a, 0x87, 0x59),
        (0x98, 0x76, 0xaa),
        (0x68, 0x97, 0xbb),
        (0xa9, 0xb7, 0xc6),
        (0xbb, 0xb5, 0x29),
        (0x80, 0x80, 0x80),
        (0xe8, 0xbf, 0x6a),
        (0x9e, 0x86, 0xc8),
        (0x56, 0xa8, 0xf5),
        (0xd0, 0xd0, 0xff),
        (0xff, 0x6b, 0x68),
    ];
    let words = [
        "fn", "let", "mut", "self", "match", "=>", "Some(x)", "return", "impl", "pub", "&str", "Vec<u8>",
    ];
    let mut rng = Lcg(0xc0de);
    let mut pick = |n: usize| (rng.next() % n as u64) as usize;
    (0..frames)
        .map(|_| {
            let mut out = b"\x1b[?2026h".to_vec();
            for row in 1..=48 {
                out.extend_from_slice(format!("\x1b[{row};1H").as_bytes());
                let mut len = 0;
                while len < 160 {
                    let (r, g, b) = COLOURS[pick(COLOURS.len())];
                    let word = words[pick(words.len())];
                    let word = &word[..word.len().min(159 - len)];
                    out.extend_from_slice(format!("\x1b[38;2;{r};{g};{b}m{word} ").as_bytes());
                    len += word.len() + 1;
                }
                assert_eq!(len, 160);
            }
            out.extend_from_slice(b"\x1b[0m\x1b[?2026l");
            out
        })
        .collect()
}

fn image_frames(frames: usize) -> Vec<Vec<u8>> {
    let mut rng = Lcg(0x1a6e);
    let mut rgb = move || {
        let [r, g, b, _] = (rng.next() as u32).to_le_bytes();
        (r, g, b)
    };
    (0..frames)
        .map(|_| {
            let mut out = b"\x1b[?2026h\x1b[H".to_vec();
            for row in 1..=48 {
                out.extend_from_slice(format!("\x1b[{row};1H").as_bytes());
                for _ in 0..160 {
                    let ((r, g, b), (br, bg, bb)) = (rgb(), rgb());
                    out.extend_from_slice(format!("\x1b[38;2;{r};{g};{b};48;2;{br};{bg};{bb}m▀").as_bytes());
                }
            }
            out.extend_from_slice(b"\x1b[0m\x1b[?2026l");
            out
        })
        .collect()
}

/// Microseconds per frame. The total also includes ned's cell walk.
#[derive(Default)]
struct Samples {
    total: Vec<f64>,
    locked: Vec<f64>,
    deferred: Vec<f64>,
}

fn time_frames<'a>(t: &mut VtTerminal, frames: impl IntoIterator<Item = &'a [u8]>, into: &mut Samples) {
    let mut state = VtRenderState::new().expect("a render state");
    let mut frame = VtFrame::default();
    let mut effects = Effects::default();
    for bytes in frames {
        t.feed(bytes, &mut effects);
        effects.clear();
        let start = Instant::now();
        state.begin_update(t).expect("phase 1");
        let phase_one = start.elapsed();
        state.end_update().expect("phase 2");
        let phase_two = start.elapsed() - phase_one;
        state.extract(&mut frame, false).expect("extraction");
        into.total.push(start.elapsed().as_secs_f64() * 1e6);
        into.locked.push(phase_one.as_secs_f64() * 1e6);
        into.deferred.push(phase_two.as_secs_f64() * 1e6);
    }
}

fn print_medians(name: &str, samples: Samples) -> (f64, f64) {
    let (total, locked, deferred) = (
        median(samples.total),
        median(samples.locked),
        median(samples.deferred),
    );
    println!("B13 {name}: extraction {total:.1} us, lock {locked:.2} us, phase 2 {deferred:.1} us");
    (total, locked)
}

fn recording(name: &str) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/data/oracles/term/out")
        .join(format!("{name}.raw"));
    fs::read(&path).expect("a recording")
}

fn terminal(cols: u16, rows: u16) -> VtTerminal {
    VtTerminal::new(&TermConfig {
        size: TermSize::new(cols, rows, 8, 20),
        ..TermConfig::default()
    })
    .expect("a terminal")
}

fn feed_all(terminal: &mut VtTerminal, bytes: &[u8]) {
    let mut effects = Effects::default();
    for slice in bytes.chunks(SLICE) {
        terminal.feed(slice, &mut effects);
        effects.clear();
    }
}

fn big_scrollback() -> VtTerminal {
    let mut t = terminal(160, 48);
    feed_all(&mut t, &log_lines(100_000));
    while t.compress_step() == Compression::Pending {}
    t
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

fn percentile(mut values: Vec<f64>, p: f64) -> f64 {
    values.sort_by(f64::total_cmp);
    let at = ((values.len() as f64 - 1.0) * p).round() as usize;
    values[at]
}

#[test]
#[ignore = "bench"]
fn b13_extraction_and_lock() {
    const FRAMES: usize = 2_000;
    let mut scenarios: Vec<(&str, Samples)> = Vec::new();
    let lines = log_lines(FRAMES + 48);
    let mut lines = lines.split_inclusive(|b| *b == b'\n');
    let mut scroll = terminal(160, 48);
    let mut effects = Effects::default();
    for line in lines.by_ref().take(48) {
        scroll.feed(line, &mut effects);
    }
    let mut samples = Samples::default();
    time_frames(&mut scroll, lines.take(FRAMES), &mut samples);
    scenarios.push(("scroll", samples));
    let tui: Vec<_> = (0..FRAMES).map(tui_frame).collect();
    let mut samples = Samples::default();
    time_frames(
        &mut terminal(160, 48),
        tui.iter().map(Vec::as_slice),
        &mut samples,
    );
    scenarios.push(("tui", samples));
    let code = code_frames(FRAMES);
    let mut samples = Samples::default();
    time_frames(
        &mut terminal(160, 48),
        code.iter().map(Vec::as_slice),
        &mut samples,
    );
    scenarios.push(("code", samples));
    let mut samples = Samples::default();
    for name in ["agent-stand-in", "htop-ghostty", "nvim-ghostty"] {
        let stream = recording(name);
        for _ in 0..50 {
            time_frames(&mut terminal(160, 48), stream.chunks(1024), &mut samples);
        }
    }
    scenarios.push(("programs", samples));
    let image = image_frames(200);
    let mut images = Samples::default();
    time_frames(
        &mut terminal(160, 48),
        image.iter().map(Vec::as_slice),
        &mut images,
    );
    let (mut extract, mut lock, mut redraw) = (0.0f64, 0.0f64, 0.0f64);
    for (name, samples) in scenarios {
        let (total, locked) = print_medians(name, samples);
        extract = extract.max(total);
        // Full styled redraws have a separate budget because they spend longer in libghostty
        // under the lock.
        if name == "code" {
            redraw = locked;
        } else {
            lock = lock.max(locked);
        }
    }
    print_medians("half-block image (not budgeted)", images);
    bench_report("B13", "term_extract", extract, "us");
    bench_report("B13", "term_lock", lock, "us");
    bench_report("B13", "term_lock_redraw", redraw, "us");
}

#[test]
#[ignore = "bench"]
fn b13_parse_throughput() {
    let corpus = log_lines(400_000);
    let corpus = &corpus[..corpus.len().min(32 << 20)];
    let mut best = Duration::MAX;
    for _ in 0..3 {
        let mut t = terminal(160, 48);
        let start = Instant::now();
        feed_all(&mut t, corpus);
        best = best.min(start.elapsed());
    }
    let mib = corpus.len() as f64 / f64::from(1 << 20);
    bench_report("B13", "vt_parse", mib / best.as_secs_f64(), "MiB/s");
}

#[test]
#[ignore = "bench"]
fn b32_reflow_of_a_compressed_scrollback() {
    let mut t = big_scrollback();
    let rows = t.scrollbar().total;
    assert!(rows > 100_000, "{rows} rows");
    let start = Instant::now();
    t.resize(TermSize::new(120, 48, 8, 20), &mut Effects::default())
        .expect("a resize");
    let reflow = start.elapsed();
    let mut plain = terminal(160, 48);
    feed_all(&mut plain, &log_lines(100_000));
    let start = Instant::now();
    plain
        .resize(TermSize::new(120, 48, 8, 20), &mut Effects::default())
        .expect("a resize");
    println!(
        "the same reflow uncompressed: {:.1} ms",
        start.elapsed().as_secs_f64() * 1e3
    );
    // `ned-term` reports `reflow_100k` for bounded reflow. The raw engine's time is informational.
    println!(
        "the engine's reflow of 100 000 compressed rows: {:.1} ms",
        reflow.as_secs_f64() * 1e3
    );
}

#[test]
#[ignore = "bench"]
fn b32_ui_wait_during_resizes() {
    let shared = Arc::new(FairMutex::new(big_scrollback()));
    let actor = {
        let shared = Arc::clone(&shared);
        thread::spawn(move || {
            for cols in [120, 160, 100, 160] {
                let mut t = shared.lock();
                t.resize(TermSize::new(cols, 48, 8, 20), &mut Effects::default())
                    .expect("a resize");
                drop(t);
                thread::sleep(Duration::from_millis(2));
            }
        })
    };
    let mut state = VtRenderState::new().expect("a render state");
    let mut frame = VtFrame::default();
    let mut waits = Vec::new();
    let mut busy = 0;
    while !actor.is_finished() {
        let start = Instant::now();
        match shared.try_lock() {
            Some(t) => {
                state.begin_update(&t).expect("phase 1");
                drop(t);
                state.end_update().expect("phase 2");
                state.extract(&mut frame, false).expect("extraction");
            }
            None => busy += 1,
        }
        waits.push(start.elapsed().as_secs_f64() * 1e3);
        thread::sleep(Duration::from_micros(500));
    }
    actor.join().expect("the actor");
    println!("{} UI frames, {busy} found the lock busy", waits.len());
    bench_report(
        "B32",
        "resize_ui_wait",
        waits.into_iter().fold(0.0, f64::max),
        "ms",
    );
}

#[test]
#[ignore = "bench"]
fn b32_page_read_during_a_flood() {
    let shared = Arc::new(FairMutex::new(big_scrollback()));
    let stop = Arc::new(AtomicBool::new(false));
    // The PTY actor feeds 16 KiB slices and publishes modes, with paced compression in a separate lock hold.
    let flood = {
        let (shared, stop) = (Arc::clone(&shared), Arc::clone(&stop));
        thread::spawn(move || {
            let corpus = log_lines(50_000);
            let modes = SharedModes::default();
            let mut pacer = CompressionPacer::default();
            let mut effects = Effects::default();
            let mut fed = 0usize;
            let start = Instant::now();
            'flood: loop {
                for slice in corpus.chunks(SLICE) {
                    if stop.load(Ordering::Acquire) {
                        break 'flood;
                    }
                    let mut t = shared.lock();
                    t.feed(slice, &mut effects);
                    modes.publish(t.input_modes());
                    let activity = t.compression_activity();
                    drop(t);
                    effects.clear();
                    let now = Instant::now();
                    if pacer.due(activity, now) {
                        let mut t = shared.lock();
                        pacer.step(now, || t.compress_step());
                    }
                    fed += slice.len();
                }
            }
            fed as f64 / f64::from(1 << 20) / start.elapsed().as_secs_f64()
        })
    };
    let mut reads = Vec::new();
    let mut text = String::new();
    for n in 0..400u32 {
        text.clear();
        let start = Instant::now();
        let first = (n * 997) % 90_000;
        let mut row = first;
        while row < first + PAGE_ROWS {
            let read = shared
                .lock()
                .read_plain_rows(row..first + PAGE_ROWS, false, &mut text)
                .expect("a page");
            assert!(read > 0);
            row += read;
        }
        reads.push(start.elapsed().as_secs_f64() * 1e3);
        thread::sleep(Duration::from_millis(2));
    }
    stop.store(true, Ordering::Release);
    let rate = flood.join().expect("the flood");
    println!("flood {rate:.0} MiB/s while reading");
    bench_report("B32", "copy_mode_key_flood", percentile(reads, 0.99), "ms");
}

const B17_LINES: usize = 100_000;

const AGENT_TERMINALS: usize = 10;

fn mib(bytes: u64) -> f64 {
    bytes as f64 / f64::from(1 << 20)
}

fn compress(t: &mut VtTerminal) {
    while t.compress_step() == Compression::Pending {}
}

#[test]
#[ignore = "bench"]
fn b17_scrollback_100k_lines() {
    let output = log_lines(B17_LINES);
    let before = resident_bytes().expect("the resident memory");
    let mut t = terminal(160, 48);
    feed_all(&mut t, &output);
    compress(&mut t);
    let after = resident_bytes().expect("the resident memory");
    assert!(
        t.scrollbar().total > B17_LINES as u64,
        "the terminal keeps every row"
    );
    let mut first = String::new();
    t.read_plain_rows(0..1, false, &mut first).expect("oldest row");
    assert!(first.starts_with("      0 "), "first line lost: {first}");
    bench_report(
        "B17",
        "scrollback_100k_lines",
        mib(after.saturating_sub(before)),
        "MiB",
    );
}

#[test]
#[ignore = "bench"]
fn b17_agent_terminals_10x100k() {
    let output = log_lines(B17_LINES);
    // The PTY actor compresses during output. Approximate that with a pass every 10,000 lines.
    let chunk = output.len() / 10;
    let before = resident_bytes().expect("the resident memory");
    let mut terminals: Vec<VtTerminal> = (0..AGENT_TERMINALS).map(|_| terminal(160, 48)).collect();
    for part in output.chunks(chunk) {
        for t in &mut terminals {
            feed_all(t, part);
            compress(t);
        }
    }
    let after = resident_bytes().expect("the resident memory");
    bench_report(
        "B17",
        "agent_terminals_10x100k",
        mib(after.saturating_sub(before)),
        "MiB",
    );
}
