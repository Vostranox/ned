// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Window smoke tests under private headless sway. Register the virtual keyboard
//! before the first window opens.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod support;

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use ned_render::Image;
use serde_json::{Value, json};
use support::{Gui, Keyboard, OUTPUT, Private, Sway, frames, has, shots_dir, tools_present, wait_for_file};

/// The pinned font's row height at scale 1.
const ROW_HEIGHT: u32 = 20;

/// Glyphs must differ from the background by more than this many luma levels.
const INK: i32 = 48;
const QUIET: Duration = Duration::from_millis(300);

const TYPED: &str = "Hello from the window smoke ";

#[test]
#[ignore = "needs sway, grim and xkbcli; run by `cargo xtask window-smoke slice`"]
fn smoke_slice() {
    if !tools_present(&[]) {
        return;
    }
    let private = Private::new("slice").expect("a private directory");
    let readme = private
        .file("README.md", "The window smoke\n\nThe slice types here.\n")
        .expect("the fixture is written");
    let sway = Sway::start(&private).expect("a private sway");
    let mut keyboard = Keyboard::start(&sway, &private).expect("the virtual keyboard registers");
    let mut gui = Gui::start(&sway, &private, &["README.md"], &[]).expect("ned-editor starts");
    gui.wait_for(Duration::from_secs(20), |l| {
        has(l, "startup-done") && frames(l) > 0
    })
    .expect("the editor starts");
    gui.wait_quiet(QUIET, Duration::from_secs(5))
        .expect("the visited file is drawn");
    let shots = shots_dir();
    fs::create_dir_all(&shots).expect("the screenshot directory");
    let before = shots.join("slice-before.png");
    sway.screenshot(&private, &before).expect("grim");

    keyboard.type_text(TYPED).expect("the keys are typed");
    keyboard.keys("C-x C-s").expect("save");
    let saved = wait_for_file(&readme, Duration::from_secs(10), |text| text.starts_with(TYPED));
    assert!(saved, "saved the typed text: {:?}", fs::read_to_string(&readme));
    gui.wait_echo(Duration::from_secs(10), "Wrote")
        .expect("the echo area says the file was written");
    gui.wait_quiet(QUIET, Duration::from_secs(5))
        .expect("the save's message is drawn");
    let after = shots.join("slice-after.png");
    sway.screenshot(&private, &after).expect("grim");
    check_typed_text(&before, &after);

    keyboard.keys("M-x").expect("open the palette");
    keyboard.type_text("editor.exit").expect("choose exit");
    keyboard.keys("RET").expect("run the command");
    gui.wait_exit_question(Duration::from_secs(10))
        .expect("the exit prompt shows");
    keyboard.type_text("y").expect("the exit prompt is answered");
    let status = gui
        .wait_exit(Duration::from_secs(10))
        .expect("editor.exit ends ned-editor");
    assert!(status.success(), "a clean exit: {status}");
    assert!(
        has(&gui.probe(), "exit "),
        "the UI ended through the exit sequence"
    );
    println!(
        "window-smoke slice: ok; screenshots {} and {}",
        before.display(),
        after.display()
    );
}

#[test]
#[ignore = "needs sway and grim; run by `cargo xtask window-smoke idle`"]
fn smoke_idle() {
    if !tools_present(&[]) {
        return;
    }
    let private = Private::new("idle").expect("a private directory");
    private
        .without_exit_confirmation()
        .expect("settings.toml is written");
    private.ends_with_its_windows().expect("settings.toml is written");
    let sway = Sway::start(&private).expect("a private sway");
    let mut gui =
        Gui::start(&sway, &private, &[], &[("NED_SYSCALL_AUDIT", "ui")]).expect("ned-editor starts");
    gui.wait_for(Duration::from_secs(20), |l| {
        has(l, "startup-done") && has(l, "audit-installed ui")
    })
    .expect("the editor starts and its UI thread is audited");
    let settled = frames(
        &gui.wait_quiet(Duration::from_secs(1), Duration::from_secs(10))
            .expect("the startup's draws end"),
    );
    let started = Instant::now();
    std::thread::sleep(Duration::from_secs(3));
    let idle_frames = frames(&gui.probe()) - settled;
    let shots = shots_dir();
    fs::create_dir_all(&shots).expect("the screenshot directory");
    let shot = shots.join("idle.png");
    sway.screenshot(&private, &shot).expect("grim");
    assert!(settled > 0, "the window drew before it went idle");
    assert_eq!(
        idle_frames,
        0,
        "frames presented in {:.1} s of idle",
        started.elapsed().as_secs_f64()
    );
    sway.close_focused(&private).expect("swaymsg kill");
    let status = gui
        .wait_exit(Duration::from_secs(10))
        .expect("closing the window ends ned-editor");
    let probe = gui.probe();
    let violations: Vec<&String> = probe.iter().filter(|l| l.starts_with("audit ")).collect();
    assert!(
        violations.is_empty(),
        "the UI thread made forbidden syscalls: {violations:#?}"
    );
    assert!(status.success(), "a clean exit: {status}");
    println!(
        "window-smoke idle: ok; 0 frames in 3 s; screenshot {}",
        shot.display()
    );
}

#[test]
#[ignore = "needs sway and grim; run by `cargo xtask window-smoke driver-fallback`"]
fn smoke_driver_fallback() {
    if !tools_present(&[]) {
        return;
    }
    let private = Private::new("driver").expect("a private directory");
    private
        .without_exit_confirmation()
        .expect("settings.toml is written");
    private.ends_with_its_windows().expect("settings.toml is written");
    seed_marker(&private, "exited", 0, Some("*nonexistent*"));
    let sway = Sway::start(&private).expect("a private sway");
    let mut gui = Gui::start(&sway, &private, &[], &[]).expect("ned-editor starts");
    gui.wait_for(Duration::from_secs(30), |l| has(l, "first-frame"))
        .expect("the window shows with every driver");
    sway.close_focused(&private).expect("swaymsg kill");
    let status = gui
        .wait_exit(Duration::from_secs(10))
        .expect("closing the window ends ned-editor");
    assert!(status.success(), "a clean exit: {status}");
    let marker = marker(&private);
    assert_eq!(
        marker["failed_vulkan_drivers"],
        json!([{ "glob": "*nonexistent*", "no_adapter": true }]),
        "the driver is forgotten for good: {marker}"
    );
    assert_ne!(marker["vulkan_driver"], "*nonexistent*", "{marker}");
    assert_eq!(marker["phase"], "exited", "{marker}");
    println!(
        "window-smoke driver-fallback: ok; the driver cached now: {}",
        marker["vulkan_driver"]
    );
}

#[test]
#[ignore = "needs sway, grim and xkbcli; run by `cargo xtask window-smoke crash-loop`"]
fn smoke_crash_loop() {
    if !tools_present(&[]) {
        return;
    }
    let private = Private::new("crash").expect("a private directory");
    private.with_area_keys().expect("settings.toml is written");
    private
        .init_lua("ned.command.define(\"hello\", { doc = \"d\", run = function(cx) cx.buffer:insert(\"hello \") end })\nned.keymap.set(\"global\", \"C-c h\", \"hello\")\n")
        .expect("init.lua is written");
    let readme = private
        .file("README.md", "# The crash loop\n")
        .expect("the fixture is written");
    seed_marker(&private, "starting", 1, None);
    let sway = Sway::start(&private).expect("a private sway");
    let mut keyboard = Keyboard::start(&sway, &private).expect("the virtual keyboard registers");
    let mut gui = Gui::start(&sway, &private, &["README.md"], &[]).expect("ned-editor starts");
    gui.wait_for(Duration::from_secs(20), |l| {
        has(l, "startup-done") && frames(l) > 0
    })
    .expect("the editor starts");
    gui.wait_echo(Duration::from_secs(10), "started in safe mode")
        .expect("the echo area holds the safe-mode banner");
    gui.wait_quiet(QUIET, Duration::from_secs(5))
        .expect("the banner is drawn");
    let shots = shots_dir();
    fs::create_dir_all(&shots).expect("the screenshot directory");
    let shot = shots.join("crash-loop.png");
    sway.screenshot(&private, &shot).expect("grim");
    let image = Image::read_png(&shot).expect("the screenshot reads");
    assert!(
        echo_ink(&image, background(&image)),
        "the echo area shows the safe-mode banner"
    );
    // Safe mode falls back to Emacs keys, where C-c is a prefix.
    keyboard.keys("C-c h").expect("try the user's binding");
    gui.wait_echo(Duration::from_secs(10), "C-c h is undefined")
        .expect("safe mode skipped the binding in init.lua");
    keyboard.keys("x C-x C-s").expect("insert and save");
    assert!(
        wait_for_file(&readme, Duration::from_secs(10), |text| text
            .starts_with("x# The crash loop")),
        "init.lua did not run: {:?}",
        fs::read_to_string(&readme)
    );
    keyboard.keys("C-x C-c").expect("C-x C-c is typed");
    gui.wait_exit_question(Duration::from_secs(10))
        .expect("the exit prompt shows");
    keyboard.type_text("y").expect("the exit prompt is answered");
    let status = gui
        .wait_exit(Duration::from_secs(10))
        .expect("C-x C-c ends ned-editor");
    assert!(status.success(), "a clean exit: {status}");
    let marker = marker(&private);
    assert_eq!(marker["phase"], "exited", "{marker}");
    assert_eq!(
        marker["consecutive_failed_starts"], 0,
        "the crash loop ended: {marker}"
    );
    println!("window-smoke crash-loop: ok; screenshot {}", shot.display());
}

#[test]
#[ignore = "needs sway; run by `cargo xtask window-smoke core-failure`"]
fn smoke_core_failure() {
    if !tools_present(&[]) {
        return;
    }
    let private = Private::new("core").expect("a private directory");
    seed_marker(&private, "exited", 0, None);
    let sway = Sway::start(&private).expect("a private sway");
    let mut gui =
        Gui::start(&sway, &private, &[], &[("NED_PROBE_CORE_FAILS", "1")]).expect("ned-editor starts");
    let status = gui
        .wait_exit(Duration::from_secs(20))
        .expect("a dead core ends ned-editor");
    assert_eq!(status.code(), Some(1), "the failure is the exit status");
    assert_eq!(marker(&private)["phase"], "starting", "the start never ran");
    let mut again = Gui::start(&sway, &private, &[], &[]).expect("ned-editor starts again");
    again
        .wait_for(Duration::from_secs(20), |l| {
            has(l, "startup-done") && has(l, "first-frame")
        })
        .expect("the editor starts and shows its window");
    assert_eq!(
        marker(&private)["consecutive_failed_starts"],
        1,
        "the next start counts the failed one"
    );
    // SIGTERM runs the exit sequence without prompting.
    again.signal("TERM").expect("kill -TERM");
    let status = again
        .wait_exit(Duration::from_secs(10))
        .expect("SIGTERM ends ned-editor");
    assert!(status.success(), "a clean exit: {status}");
    assert_eq!(marker(&private)["phase"], "exited", "the marker records it");
    println!("window-smoke core-failure: ok");
}

fn seed_marker(private: &Private, phase: &str, failed: u32, driver: Option<&str>) {
    let marker = json!({
        "format": "ned.startup",
        "version": 1,
        "phase": phase,
        "pid": 1,
        "started_at": 0,
        "consecutive_failed_starts": failed,
        "vulkan_driver": driver,
        "last_report": [],
    });
    fs::create_dir_all(private.state()).expect("the state directory");
    fs::write(private.state().join("startup.json"), marker.to_string()).expect("the marker is seeded");
}

fn marker(private: &Private) -> Value {
    let text = fs::read_to_string(private.state().join("startup.json")).expect("ned-editor wrote its marker");
    serde_json::from_str(&text).expect("the marker is JSON")
}

fn check_typed_text(before: &Path, after: &Path) {
    let before = Image::read_png(before).expect("the first screenshot reads");
    let after = Image::read_png(after).expect("the second screenshot reads");
    assert_eq!(
        (after.width(), after.height()),
        OUTPUT,
        "the window fills the output"
    );
    let background = background(&after);
    let first_row = 0..ROW_HEIGHT;
    let text_x = (0..after.width())
        .find(|&x| first_row.clone().any(|y| before.pixel(x, y) != after.pixel(x, y)))
        .expect("typing changed the first line");
    // The original line shifts by the full width of the insertion. Measure that
    // shift once so rounding a fractional glyph advance can't accumulate drift.
    let rightmost_ink = |image: &Image| {
        (text_x..image.width())
            .rev()
            .find(|&x| first_row.clone().any(|y| ink(image.pixel(x, y), background)))
            .expect("the original first line is visible")
    };
    let width = rightmost_ink(&after)
        .checked_sub(rightmost_ink(&before))
        .expect("the original line moved to the right");
    let cells = TYPED.chars().count() as u32;
    let boundary = |i: usize| text_x + (i as u32 * width + cells / 2) / cells;
    for (i, c) in TYPED.chars().enumerate() {
        let x = boundary(i);
        let end = boundary(i + 1);
        // Sample the middle half to exclude adjacent glyphs and the caret.
        let inset = (end - x) / 4;
        let inked =
            (x + inset..end - inset).any(|x| first_row.clone().any(|y| ink(after.pixel(x, y), background)));
        assert_eq!(
            inked,
            !c.is_whitespace(),
            "cell {i} (`{c}`) at x = {x}: the typed text is drawn where it belongs"
        );
    }
    assert!(
        !echo_ink(&before, background),
        "the echo area was empty before the save"
    );
    assert!(
        echo_ink(&after, background),
        "the echo area shows the save's message"
    );
}

/// The window's background: the end of its first row, where no text reaches.
fn background(image: &Image) -> [u8; 4] {
    image.pixel(image.width() - 4, ROW_HEIGHT / 2)
}

fn echo_ink(image: &Image, background: [u8; 4]) -> bool {
    let echo = image.height() - ROW_HEIGHT..image.height();
    (0..image.width()).any(|x| echo.clone().any(|y| ink(image.pixel(x, y), background)))
}

fn ink(pixel: [u8; 4], background: [u8; 4]) -> bool {
    let luma = |p: [u8; 4]| 299 * i32::from(p[0]) + 587 * i32::from(p[1]) + 114 * i32::from(p[2]);
    (luma(pixel) - luma(background)).abs() > INK * 1000
}
