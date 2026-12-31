// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Desktop latency on Windows and macOS. Target the test window or process directly
//! so a focus change cannot send keys to another application.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod support;

use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use ned_base::budget::bench_report;

use ned_platform::test_tools::{self, KeyTarget, PostedKey, Scratch};

const KEYS: usize = 120;
const WARMUP: usize = 10;

/// Allow each key its own frame.
const PACE: Duration = Duration::from_millis(60);

const GLIDES: usize = 10;
const GLIDE_MS: u32 = 150;
const GLIDE_PACE: Duration = Duration::from_millis(500);

const START_LIMIT: Duration = Duration::from_secs(60);

/// Must match the probe's `key-path` order.
const PATH: [&str; 10] = [
    "to_core", "command", "build", "publish", "to_ui", "ui_wait", "prepare", "acquire", "submit", "present",
];

const ACQUIRE: usize = 7;

#[test]
#[ignore = "bench: needs a macOS or Windows desktop; run by `cargo xtask bench --report B56` there"]
fn b56_key_to_screen() {
    if !KeyTarget::SUPPORTED {
        eprintln!("bench b56: not measured: it measures the macOS and Windows desktops");
        return;
    }
    // A display the idle timer turned off shows no frame (and the present calls then wait for nothing).
    let _display = test_tools::display_on();
    let init = std::env::var("NED_BENCH_INIT").unwrap_or_default();
    let keys = run("b56", &init, |window| {
        for key in [PostedKey::Down, PostedKey::Up] {
            for _ in 0..KEYS {
                assert!(window.post(key), "a key is posted");
                thread::sleep(PACE);
            }
        }
    });
    // With DX12 Mailbox, the UI must pace glides because present does not wait for refresh.
    let glide_init = format!("{init}\nned.opt.window.smooth_scroll_ms = {GLIDE_MS}\n");
    let glides = run("b56-glide", &glide_init, |window| {
        for key in [PostedKey::PageDown, PostedKey::PageUp] {
            for _ in 0..GLIDES {
                assert!(window.post(key), "a key is posted");
                thread::sleep(GLIDE_PACE);
            }
        }
    });
    if report_keys(&keys, refresh(&keys)) {
        report_glides(&glides, refresh(&glides));
    }
}

fn run(name: &str, init: &str, drive: impl FnOnce(KeyTarget)) -> Vec<String> {
    println!("bench {name}: starting a private ned-editor (Ctrl-C stops the benchmark)");
    // A short root leaves room for the instance socket even under macOS’s per-user TMPDIR.
    let scratch = Scratch::with_prefix("b56").expect("a scratch directory");
    let file = scratch.join("code.rs");
    let code: String = (0..2_000)
        .map(|i| format!("fn item_{i}(x: u32) -> u32 {{ x.wrapping_mul({i}) + {i} }} // line {i}\n"))
        .collect();
    fs::write(&file, code).expect("the file is written");
    let probe = scratch.join("probe.txt");
    let mut gui = Running(start(&scratch, &file, &probe, init));
    let window = settled(&mut gui.0, &probe);
    drive(window);
    thread::sleep(Duration::from_millis(500));
    gui.close(window);
    let log = fs::read_to_string(scratch.join("stderr.log")).unwrap_or_default();
    for line in log
        .lines()
        .filter(|l| l.contains(" WARN ") || l.contains(" ERROR "))
        .take(20)
    {
        println!("bench {name}: ned-editor: {line}");
    }
    fs::read_to_string(&probe)
        .expect("the probe file")
        .lines()
        .map(str::to_owned)
        .collect()
}

fn start(scratch: &Path, file: &Path, probe: &Path, init: &str) -> Child {
    let mut cmd = Command::new(support::gui());
    // Isolate the instance pipe so a running editor cannot take the test file.
    cmd.env("NED_APPNAME", format!("b56-{}", std::process::id()));
    for (var, dir) in [
        ("NED_CONFIG_DIR", "config"),
        ("NED_DATA_DIR", "data"),
        ("NED_STATE_DIR", "state"),
        ("NED_CACHE_DIR", "cache"),
        ("TEMP", "tmp"),
        ("TMP", "tmp"),
        ("TMPDIR", "tmp"),
        ("XDG_RUNTIME_DIR", "tmp"),
        ("APPDATA", "appdata"),
        ("LOCALAPPDATA", "localappdata"),
        ("USERPROFILE", "home"),
        ("HOME", "home"),
    ] {
        let dir = scratch.join(dir);
        fs::create_dir_all(&dir).expect("a profile directory");
        cmd.env(var, dir);
    }
    fs::write(scratch.join("config").join("init.lua"), init).expect("init.lua is written");
    cmd.env("NED_PROBE", probe)
        .arg(file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(fs::File::create(scratch.join("stderr.log")).expect("a log file"));
    cmd.spawn().expect("ned-editor starts")
}

fn settled(gui: &mut Child, probe: &Path) -> KeyTarget {
    let started = Instant::now();
    loop {
        let first = fs::read_to_string(probe).is_ok_and(|p| p.contains("first-frame "));
        if first && let Some(window) = KeyTarget::of(gui.id()) {
            window.prepare().expect("the bench can post keys to ned-editor");
            thread::sleep(Duration::from_secs(2));
            return window;
        }
        if let Ok(Some(status)) = gui.try_wait() {
            let log = probe.with_file_name("stderr.log");
            let log = fs::read_to_string(log).unwrap_or_default();
            let lines: Vec<&str> = log.lines().collect();
            let tail = lines[lines.len().saturating_sub(20)..].join("\n");
            panic!("ned-editor ended before its first frame: {status}; its log ends:\n{tail}");
        }
        if started.elapsed() > START_LIMIT {
            panic!("no first frame within {START_LIMIT:?}");
        }
        thread::sleep(Duration::from_millis(100));
    }
}

struct Running(Child);

impl Running {
    /// Lets the editor flush its last probe lines on normal exit.
    fn close(mut self, window: KeyTarget) {
        window.close();
        let asked = Instant::now();
        while asked.elapsed() < Duration::from_secs(10) {
            if let Some(status) = self.0.try_wait().ok().flatten() {
                support::with_every_probe_line(status).unwrap_or_else(|err| panic!("{err}"));
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn values_ms(lines: &[String], prefix: &str) -> Vec<f64> {
    lines
        .iter()
        .filter_map(|l| l.strip_prefix(prefix))
        .filter_map(|v| v.trim().parse::<f64>().ok())
        .map(|us| us / 1e3)
        .collect()
}

/// Use DWM's composition period on Windows and the monitor's nominal rate elsewhere.
fn refresh(lines: &[String]) -> Option<Duration> {
    if ned_platform::RUNNING_ON_WINDOWS {
        return ned_platform::gui::presentation::desktop_refresh();
    }
    let mhz: u32 = lines
        .iter()
        .find_map(|line| line.strip_prefix("display-millihertz "))?
        .parse()
        .ok()?;
    Some(Duration::from_nanos(
        1_000_000_000_000u64.checked_div(u64::from(mhz))?,
    ))
}

fn in_refreshes(refresh: Option<Duration>) -> Option<impl Fn(f64) -> f64> {
    let refresh = refresh.map(|r| r.as_secs_f64() * 1e3).filter(|r| *r > 0.0)?;
    Some(move |ms: f64| ms / refresh)
}

fn report_keys(lines: &[String], refresh: Option<Duration>) -> bool {
    let present = values_ms(lines, "key-to-present ");
    let screen = values_ms(lines, "key-to-scanout ");
    let way = values_ms(lines, "present-to-scanout ");
    let carried = lines.iter().filter(|l| *l == "key-carried").count();
    println!(
        "bench b56: {} keys presented, {} timed to the screen ({carried} with a later frame than their own), {} frames shown; the desktop refreshes every {refresh:?}",
        present.len(),
        screen.len(),
        way.len(),
    );
    // A locked or sleeping display can let present return without waiting for a refresh.
    if way.is_empty() {
        println!(
            "bench b56: not measured: the display showed none of the frames (off, or the desktop locked)"
        );
        return false;
    }
    assert!(
        present.len() * 100 >= 2 * KEYS * 95,
        "only {} of {} keys presented",
        present.len(),
        2 * KEYS
    );
    let paths: Vec<Vec<f64>> = lines
        .iter()
        .filter_map(|l| l.strip_prefix("key-path "))
        .map(|l| {
            l.split_whitespace()
                .filter_map(|v| v.parse::<f64>().ok())
                .map(|us| us / 1e3)
                .collect()
        })
        .filter(|v: &Vec<f64>| v.len() == PATH.len())
        .collect();
    // The probe emits one `key-path` per `key-to-present`, in the same order.
    if let Some((slowest, ms)) = present.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)) {
        let way: Vec<String> = paths.get(slowest).map_or_else(Vec::new, |p| {
            PATH.iter()
                .zip(p)
                .map(|(step, ms)| format!("{step} {ms:.3}"))
                .collect()
        });
        println!(
            "bench b56: the slowest key, #{slowest}: key -> present {ms:.3} ms ({})",
            way.join(", ")
        );
    }
    let acquire_max = paths.iter().map(|p| p[ACQUIRE]).fold(0.0, f64::max);
    let counted = drop_warmups(present);
    bench_report("B56", "key_to_present_p50", percentile(&counted, 50.0), "ms");
    bench_report("B56", "key_to_present_p95", percentile(&counted, 95.0), "ms");
    // Untimed frames carry keys to the next timestamp. With over 5% missing, sample
    // order no longer reliably identifies warm-up keys.
    if screen.len() * 100 >= 2 * KEYS * 95 {
        let screen = drop_warmups(screen);
        let (p50, p95, way_p50) = (
            percentile(&screen, 50.0),
            percentile(&screen, 95.0),
            percentile(&way, 50.0),
        );
        bench_report("B56", "key_to_scanout_p50", p50, "ms");
        bench_report("B56", "key_to_scanout_p95", p95, "ms");
        bench_report("B56", "present_to_scanout_p50", way_p50, "ms");
        // Set limits in refreshes so the same frame count is comparable across displays.
        if let Some(refreshes) = in_refreshes(refresh) {
            bench_report("B56", "key_to_scanout_refreshes_p50", refreshes(p50), "refreshes");
            bench_report("B56", "key_to_scanout_refreshes_p95", refreshes(p95), "refreshes");
            bench_report(
                "B56",
                "present_to_scanout_refreshes_p50",
                refreshes(way_p50),
                "refreshes",
            );
        } else {
            println!("bench b56: not measured in refreshes: the desktop's refresh is not known");
        }
    } else {
        println!(
            "bench b56: key -> screen not measured: {} of {} keys timed (at least 95 % needed)",
            screen.len(),
            2 * KEYS
        );
    }
    let paths = drop_warmups(paths);
    for (i, step) in PATH.iter().enumerate() {
        let samples: Vec<f64> = paths.iter().map(|p| p[i]).collect();
        bench_report(
            "B56",
            &format!("path_{step}_p50"),
            percentile(&samples, 50.0),
            "ms",
        );
    }
    bench_report("B56", "path_acquire_max", acquire_max, "ms");
    true
}

/// A gap of at least 1.5 refreshes indicates a repeated frame.
fn report_glides(lines: &[String], refresh: Option<Duration>) {
    let Some(refreshes) = in_refreshes(refresh) else {
        println!("bench b56: glides not measured: the desktop's refresh is not known");
        return;
    };
    let keys = values_ms(lines, "key-to-present ").len();
    assert!(
        keys * 100 >= 2 * GLIDES * 95,
        "only {keys} glide keys reached a frame"
    );
    // A gap longer than half a glide is the pause between two keys.
    let gaps: Vec<f64> = values_ms(lines, "shown-gap ")
        .into_iter()
        .filter(|ms| *ms < f64::from(GLIDE_MS) / 2.0)
        .map(refreshes)
        .collect();
    let repeats = gaps.iter().filter(|r| **r >= 1.5).count();
    let carried = lines.iter().filter(|l| *l == "key-carried").count();
    println!(
        "bench b56: glides: {} gaps between frames shown, {repeats} of them 1.5 refreshes or more; {carried} keys timed with a later frame",
        gaps.len()
    );
    if gaps.len() < 2 * GLIDES {
        println!("bench b56: glides not measured: too few frames shown while gliding");
        return;
    }
    bench_report(
        "B56",
        "glide_gap_refreshes_p50",
        percentile(&gaps, 50.0),
        "refreshes",
    );
    bench_report(
        "B56",
        "glide_gap_refreshes_p95",
        percentile(&gaps, 95.0),
        "refreshes",
    );
    bench_report(
        "B56",
        "glide_repeats_pct",
        100.0 * repeats as f64 / gaps.len() as f64,
        "%",
    );
}

/// Down and Up each start a fresh warm-up.
fn drop_warmups<T>(samples: Vec<T>) -> Vec<T> {
    samples
        .into_iter()
        .enumerate()
        .filter(|(i, _)| *i % KEYS >= WARMUP)
        .map(|(_, v)| v)
        .collect()
}

fn percentile(samples: &[f64], p: f64) -> f64 {
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}
