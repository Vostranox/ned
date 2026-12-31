// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! GUI benchmarks distinguish app presentation from display scanout. Skipped or lost
//! frames cannot end a sample. On Windows these tests need an interactive session.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod support;

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use ned_base::budget::bench_report;
use ned_platform::mem::resident_bytes_of;
use ned_platform::test_tools::{posix_shell_vars, process_cpu, threads_of};
use support::{
    Gui, Keyboard, ON_THE_DESKTOP, Presented, Private, Sway, bench_missing, frames, has, missing_tool,
    on_path, percentile, values, workspace,
};

const B1_KEYS: usize = 160;
const B1_WARMUP: usize = 10;

/// Space keys more than one refresh apart.
const B1_PACE_MS: u64 = 50;

const CORPUS_FILES: usize = 240;
const CORPUS_ITERATIONS: usize = 2_500;
const CORPUS_WORD: &str = "lookupface";
const CORPUS_EVERY: usize = 48;

/// Keep grep running for roughly the duration of the typing trial.
const GREP_ROUNDS: usize = 60;
const GREP_PAUSE_S: f64 = 0.2;

const REPARSED_ITERATIONS: usize = 120_000;

/// The timer toggles the last letter of `CORPUS_WORD`.
const PICKER_INPUT: &str = "lookupfac";

const LOAD_RAMP: Duration = Duration::from_millis(1_500);

/// Reject a run if background threads used less than this fraction of one CPU.
const LOAD_MIN_CPUS: f64 = 0.5;

const B7_TRIALS: usize = 20;

/// The first start fills the driver cache.
const B8_STARTS: usize = 6;

const B14_IDLE: Duration = Duration::from_secs(10);

/// Startup work can wake the core about 1.5 s after the window settles.
const B14_SETTLED: Duration = Duration::from_secs(3);
const B14_SETTLE_LIMIT: Duration = Duration::from_secs(30);

const B37_IDLE: Duration = Duration::from_secs(2);

const CORE_THREAD: &str = "ned-core";

const SPIN_LUA: &str = r#"
ned.command.define("bench-spin", { doc = "Spin until C-g.", run = function() while true do end end })
ned.keymap.set("global", "<f5>", "bench-spin")
trials = 0
ned.command.define("bench-trial", {
  doc = "Show the next trial's number.",
  run = function() trials = trials + 1; ned.message("trial %d", trials) end,
})
ned.keymap.set("global", "<f6>", "bench-trial")
"#;

const HOOK_LUA: &str = r#"
edits = 0
ned.on("buffer.changed", function() edits = edits + 1 end)
"#;

/// `window.other` returns focus to the typing window while keeping the picker search active.
const LOAD_LUA: &str = r#"
@SHELL@
ned.keymap.set("global", "<f7>", "bench-load")
ned.keymap.set("global", "<f9>", "grep.project")
ned.keymap.set("prompt", "<f8>", "window.other")

local function prompt_input()
  for _, view in ipairs(ned.view.list()) do
    if view.role == "prompt" then return view.buffer end
  end
end

ned.command.define("bench-load", {
  doc = "Start the loaded B1 bench's grep, reparse and picker load.",
  run = function()
    local typed = ned.window.current()
    local grep = ned.compile.run({ command = "@GREP@", cwd = [[@CORPUS@]], buffer = "bench-grep" })
    while not grep:buffer() do ned.sleep(10) end
    local reparsed = ned.buffer.visit([[@REPARSED@]])
    typed:split("right"):set_buffer(reparsed)
    typed:select()
    local braced = false
    -- Each edit is followed by the idle start (0.3 s), so a whole-file reparse runs while the keys are typed.
    ned.timer.every(400, function()
      if braced then reparsed:delete(0, 2) else reparsed:insert(0, "{\n") end
      braced = not braced
    end)
    local longer = false
    ned.timer.every(400, function()
      local input = prompt_input()
      if not input then return end
      local len = input:len()
      if longer then input:delete(len - 1, len) else input:insert(len, "e") end
      longer = not longer
    end)
    ned.fs.write([[@RUNNING@]], "timers\n")
  end,
})
"#;

fn load_lua(load: &Load) -> String {
    let grep = grep_loop();
    let shell: String = posix_shell_vars()
        .iter()
        .map(|(name, value)| {
            format!(
                "ned.env.set([[{}]], [[{}]])\n",
                name.to_string_lossy(),
                value.to_string_lossy()
            )
        })
        .collect();
    let load = LOAD_LUA
        .replace("@SHELL@", &shell)
        .replace("@REPARSED@", &load.reparsed.to_string_lossy())
        .replace("@CORPUS@", &load.corpus.to_string_lossy())
        .replace("@RUNNING@", &load.running.to_string_lossy())
        .replace("@GREP@", &grep);
    format!("{HOOK_LUA}{load}")
}

fn corpus_source(iterations: usize) -> String {
    let mut text = String::new();
    for (i, line) in c_source(iterations).lines().enumerate() {
        text.push_str(line);
        if i % CORPUS_EVERY == CORPUS_EVERY - 1 {
            text.push_str(" /* ");
            text.push_str(CORPUS_WORD);
            text.push_str(" */");
        }
        text.push('\n');
    }
    text
}

fn c_source(iterations: usize) -> String {
    let mut text = String::from("#include <stdio.h>\n\n");
    for i in 0..iterations {
        text.push_str(&match i % 6 {
            0 => format!("static int glyph_row_{i}(struct it *it, int x)\n"),
            1 => "{\n".to_owned(),
            2 => format!("  int width = it->pixel_width * {i} + x;\n"),
            3 => "  if (width > it->last_visible_x)\n    return 0;\n".to_owned(),
            4 => format!("  return width % {};\n", i % 97 + 1),
            _ => "}\n".to_owned(),
        });
    }
    text
}

fn session(
    what: &str,
    init: &str,
    args: &[&str],
    files: &[(&str, String)],
) -> Option<(Private, Sway, Keyboard, Gui)> {
    if let Some(tool) = bench_missing() {
        eprintln!("bench {what}: not measured: no {tool}");
        return None;
    }
    let private = Private::new(what).expect("a private directory");
    for (name, contents) in files {
        private.file(name, contents).expect("a fixture is written");
    }
    Some(started(private, init, args))
}

fn started(private: Private, init: &str, args: &[&str]) -> (Private, Sway, Keyboard, Gui) {
    private.with_area_keys().expect("settings.toml is written");
    private.init_lua(init).expect("init.lua is written");
    let sway = Sway::start(&private).expect("a private sway");
    let keyboard = Keyboard::start(&sway, &private).expect("the virtual keyboard registers");
    let mut gui = Gui::start(&sway, &private, args, &[]).expect("ned-editor starts");
    gui.wait_for(Duration::from_secs(30), |l| {
        has(l, "startup-done") && has(l, "first-frame")
    })
    .expect("the editor starts");
    gui.wait_quiet(Duration::from_millis(300), Duration::from_secs(10))
        .expect("the window settles");
    (private, sway, keyboard, gui)
}

fn quit(keyboard: &mut Keyboard, gui: &mut Gui, modified: bool) {
    const PROMPT: Duration = Duration::from_secs(10);
    keyboard.keys("C-x C-c").expect("C-x C-c is typed");
    if modified {
        gui.wait_echo(PROMPT, "Save file ")
            .expect("the save question shows");
        keyboard.keys("n").expect("n is typed");
    }
    gui.wait_exit_question(PROMPT).expect("the exit question shows");
    keyboard.keys("y").expect("y is typed");
    let status = gui.wait_exit(Duration::from_secs(10)).expect("ned-editor exits");
    assert!(status.success(), "a clean exit: {status}");
}

#[test]
#[ignore = "bench: needs sway; run by `cargo xtask bench --report B1`"]
fn b1_key_to_present() {
    let file = ("xdisp.c", c_source(3_000));
    let Some((_private, _sway, mut keyboard, mut gui)) = session("b1", HOOK_LUA, &["xdisp.c"], &[file])
    else {
        return;
    };
    keyboard.pace(B1_PACE_MS).expect("the pace is set");
    keyboard.keys("C-n C-n C-e").expect("the cursor moves");
    let typed: String = "abcdefghij".chars().cycle().take(B1_KEYS).collect();
    keyboard.type_text(&typed).expect("the text is typed");
    let lines = gui
        .wait_for(Duration::from_secs(10), |l| {
            values(l, "key-to-present ").len() >= B1_KEYS + 3
        })
        .expect("every key is presented");
    let samples: Vec<f64> = values(&lines, "key-to-present ")
        .into_iter()
        .skip(3 + B1_WARMUP)
        .map(|us| us / 1e3)
        .collect();
    bench_report("B1", "key_to_present_p50", percentile(&samples, 50.0), "ms");
    bench_report("B1", "key_to_present_p99", percentile(&samples, 99.0), "ms");
    // Discarded frames carry their keys to the next scanout. The last keys may never
    // get a timestamp if the window closes first.
    let keys = B1_KEYS + 3;
    let (mut timed, mut since) = (0, Instant::now());
    let deadline = Instant::now() + Duration::from_secs(5);
    while timed < keys && since.elapsed() < Duration::from_millis(500) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
        let now = values(&gui.probe(), "key-to-scanout ").len();
        if now != timed {
            (timed, since) = (now, Instant::now());
        }
    }
    let lines = gui.probe();
    let carried = lines.iter().filter(|l| *l == "key-carried").count();
    println!("bench b1: {timed} of {keys} keys timed to the screen, {carried} with a later frame");
    if timed * 100 >= keys * 95 {
        let screen: Vec<f64> = values(&lines, "key-to-scanout ")
            .into_iter()
            .skip(3 + B1_WARMUP)
            .map(|us| us / 1e3)
            .collect();
        bench_report("B1", "key_to_scanout_p50", percentile(&screen, 50.0), "ms");
        bench_report("B1", "key_to_scanout_p99", percentile(&screen, 99.0), "ms");
    } else {
        println!("bench b1: key -> screen not measured: at least 95 % of the keys must be timed");
    }
    quit(&mut keyboard, &mut gui, true);
}

#[test]
#[ignore = "bench: needs sway; run by `cargo xtask bench --report B1`"]
fn b1_key_to_present_loaded_all_cores() {
    if let Some(tool) = bench_missing() {
        eprintln!("bench b1-loaded: not measured: no {tool}");
        return;
    }
    let private = Private::new("b1-loaded").expect("a private directory");
    let load = write_load(&private);
    private
        .file("xdisp.c", &c_source(3_000))
        .expect("xdisp.c is written");
    // Keep the search inside the fixture even when the target directory is in a project.
    private
        .file(".project", "")
        .expect("the project marker is written");
    let init = load_lua(&load);
    let (_private, _sway, mut keyboard, mut gui) = started(private, &init, &["xdisp.c"]);
    keyboard.keys("<f7>").expect("<f7> starts the load");
    wait_file(&load.running, Duration::from_secs(30)).expect("the load runs");
    keyboard.keys("<f9>").expect("<f9> opens the picker");
    keyboard
        .type_text(PICKER_INPUT)
        .expect("the picker's input is typed");
    keyboard.keys("<f8>").expect("<f8> leaves the picker open");
    thread::sleep(LOAD_RAMP);
    keyboard.keys("C-n C-n C-e").expect("the cursor moves");
    // Three setup commands, the picker's input and the three moves.
    let setup = PICKER_INPUT.len() + 6;
    gui.wait_for(Duration::from_secs(10), |l| {
        values(l, "key-to-present ").len() >= setup
    })
    .expect("the setup's keys are presented");
    let (cpu_before, typing) = (background_cpu(gui.pid()), Instant::now());
    keyboard.pace(B1_PACE_MS).expect("the pace is set");
    let typed: String = "abcdefghij".chars().cycle().take(B1_KEYS).collect();
    keyboard.type_text(&typed).expect("the text is typed");
    let lines = gui
        .wait_for(Duration::from_secs(20), |l| {
            values(l, "key-to-present ").len() >= setup + B1_KEYS
        })
        .expect("every key is presented");
    let (busy, took) = (background_cpu(gui.pid()) - cpu_before, typing.elapsed());
    let cpus = busy / took.as_secs_f64();
    eprintln!(
        "bench b1 loaded: the editor's other threads used {busy:.2} CPU-s in {:.2} s of typing \
         ({cpus:.2} CPUs)",
        took.as_secs_f64()
    );
    assert!(
        cpus >= LOAD_MIN_CPUS,
        "the load did not run: {cpus:.2} CPUs busy besides the UI and the core (at least {LOAD_MIN_CPUS})"
    );
    let samples: Vec<f64> = values(&lines, "key-to-present ")
        .into_iter()
        .skip(setup + B1_WARMUP)
        .map(|us| us / 1e3)
        .collect();
    bench_report(
        "B1",
        "key_to_present_loaded_p50",
        percentile(&samples, 50.0),
        "ms",
    );
    bench_report(
        "B1",
        "key_to_present_loaded_p99",
        percentile(&samples, 99.0),
        "ms",
    );
    if ON_THE_DESKTOP {
        // Windows lacks SIGTERM and the load makes exit prompts unpredictable.
        gui.kill().expect("ned-editor ends");
        return;
    }
    // SIGTERM skips exit prompts and shuts down the running grep.
    gui.signal("TERM").expect("SIGTERM is sent");
    let status = gui
        .wait_exit(Duration::from_secs(10))
        .expect("SIGTERM ends ned-editor");
    assert!(status.success(), "a clean exit: {status}");
}

/// CPU seconds outside the UI and core, including threads that already ended.
fn background_cpu(pid: u32) -> f64 {
    let total = process_cpu(pid).expect("the CPU time of ned-editor");
    let foreground: Duration = threads_of(pid)
        .expect("the threads of ned-editor")
        .iter()
        .filter(|t| t.main || t.name == CORE_THREAD)
        .map(|t| t.cpu)
        .sum();
    total.saturating_sub(foreground).as_secs_f64()
}

const SWITCH_WARM: usize = 20;

const SWITCH_LUA: &str = r#"
ned.opt.keys.scheme = "ned-adv360"
ned.option.set("prompt.layout", "float")
ned.env.set("SHELL", "/bin/sh")
ned.keymap.set("global", "C-x b", "buffer.switch")
ned.keymap.set("global", "<f7>", "bench-buffers")
ned.keymap.set("global", "<f8>", "bench-member")
local root = "@ROOT@"

local function buffers()
  local names = { "src/module_%d.rs", "notes_%d.md", "src/config_%d.toml" }
  for k = 0, @FILES@ - 1 do
    ned.buffer.visit(root .. "/" .. string.format(names[k % 3 + 1], k))
  end
  if @TOOLS@ then
    for k = 1, 3 do
      ned.terminal.open { name = "shell " .. k, cwd = root, placement = "hidden" }
    end
    ned.dir.open(root .. "/src")
    local view = ned.view.current()
    view:set_buffer(ned.buffer.visit(root .. "/blob.bin"))
    -- The hex view, where the build has it.
    pcall(ned.command.run, "hex.mode")
    view:set_buffer(ned.buffer.visit(root .. "/repo/a.txt"))
    ned.command.run("git.status_dwim")
    local listing = ned.dir.open(root)
    local at
    for _ = 1, 500 do
      at = listing:text():find(" pack.zip\n", 1, true)
      if at then break end
      ned.sleep(20)
    end
    assert(at, "the listing lists pack.zip")
    ned.view.current():set_selections({ at })
  end
end

ned.command.define("bench-buffers", {
  doc = "Open the switch card bench's buffers.",
  run = function()
    local ok, err = pcall(buffers)
    ned.fs.write("@READY@", ok and "buffers\n" or tostring(err))
  end,
})

ned.command.define("bench-member", {
  doc = "Put the cursor on the archive's member, where the build lists archives.",
  run = function()
    local at
    for _ = 1, 50 do
      at = ned.buffer.current():text():find(" module_0.rs\n", 1, true)
      if at then break end
      ned.sleep(20)
    end
    if at then ned.view.current():set_selections({ at }) end
    ned.fs.write("@READY@", at and "member\n" or "none\n")
  end,
})
"#;

/// The matcher runs off the core thread, so rows can appear after the first card frame.
#[test]
#[ignore = "bench: needs sway; run by hand with --nocapture"]
fn switch_card_to_present() {
    if let Some(tool) = missing_tool() {
        eprintln!("bench switch card: not measured: `{tool}` is not installed");
        return;
    }
    switch_card("5", 4, false);
    switch_card("40", 28, true);
}

fn switch_card(label: &str, files: usize, tools: bool) {
    let private = Private::new(&format!("switch-{label}")).expect("a private directory");
    let root = private.project();
    fs::create_dir_all(root.join("src")).expect("the project");
    for k in 0..files {
        let name = ["src/module_", "notes_", "src/config_"][k % 3];
        let ext = ["rs", "md", "toml"][k % 3];
        private
            .file(&format!("{name}{k}.{ext}"), "text\n")
            .expect("a file");
    }
    fs::write(root.join("blob.bin"), b"\x80\x81abc\xff").expect("a file");
    if tools {
        git_fixture(&root.join("repo"));
        let status = Command::new("bsdtar")
            .args(["--format", "zip", "-cf", "pack.zip", "-C", "src", "."])
            .current_dir(&root)
            .status()
            .expect("bsdtar runs");
        assert!(status.success(), "the archive");
    }
    let ready = private.root().join("bench-ready");
    let init = SWITCH_LUA
        .replace("@ROOT@", &root.to_string_lossy())
        .replace("@FILES@", &files.to_string())
        .replace("@TOOLS@", &tools.to_string())
        .replace("@READY@", &ready.to_string_lossy());
    private.init_lua(&init).expect("init.lua is written");
    let sway = Sway::start_at(&private, 240).expect("a private sway");
    let mut keyboard = Keyboard::start(&sway, &private).expect("the virtual keyboard registers");
    let mut gui = Gui::start(&sway, &private, &[], &[]).expect("ned-editor starts");
    gui.wait_for(Duration::from_secs(30), |l| {
        has(l, "startup-done") && has(l, "first-frame")
    })
    .expect("the editor starts");
    keyboard.keys("<f7>").expect("<f7> opens the buffers");
    wait_file(&ready, Duration::from_secs(60)).expect("the buffers open");
    let said = fs::read_to_string(&ready).expect("the ready file");
    assert_eq!(said, "buffers\n", "the buffers open");
    if tools {
        keyboard.keys("RET").expect("RET opens the archive");
        thread::sleep(Duration::from_millis(500));
        fs::remove_file(&ready).expect("the ready file");
        keyboard.keys("<f8>").expect("<f8> finds the member");
        wait_file(&ready, Duration::from_secs(10)).expect("the member is looked for");
        if fs::read_to_string(&ready).is_ok_and(|said| said == "member\n") {
            keyboard.keys("RET").expect("RET opens the member");
        }
    }
    gui.wait_quiet(Duration::from_millis(500), Duration::from_secs(30))
        .expect("the window settles");
    let opens: Vec<Open> = (0..=SWITCH_WARM)
        .map(|_| open_card(&mut keyboard, &mut gui))
        .collect();
    let (cold, warm) = opens.split_first().expect("the cold open");
    let median = |pick: fn(&Open) -> Option<f64>| {
        let samples: Vec<f64> = warm.iter().filter_map(pick).collect();
        percentile(&samples, 50.0)
    };
    let ms = |v: Option<f64>| v.map_or_else(|| "lost".to_owned(), |v| format!("{v:.1} ms"));
    println!(
        "SWITCH-GUI {label}: {files} files{}; cold: app {}, external {}, settled {} ({} frames after); \
         warm median: app {:.1} ms, external {:.1} ms, settled {:.1} ms; frames after the first: {:?}",
        if tools { " and the tool buffers" } else { "" },
        ms(Some(cold.app)),
        ms(cold.external),
        ms(Some(cold.settled)),
        cold.later,
        median(|o| Some(o.app)),
        median(|o| o.external),
        median(|o| Some(o.settled)),
        warm.iter().map(|o| o.later).collect::<Vec<_>>(),
    );
    gui.signal("TERM").expect("SIGTERM is sent");
    gui.wait_exit(Duration::from_secs(10))
        .expect("SIGTERM ends ned-editor");
}

fn git_fixture(dir: &Path) {
    fs::create_dir_all(dir).expect("the repository's directory");
    fs::write(dir.join("a.txt"), "a\n").expect("a.txt");
    for args in [
        &["init", "-q"][..],
        &["add", "a.txt"],
        &[
            "-c",
            "user.name=bench",
            "-c",
            "user.email=bench@example.invalid",
            "commit",
            "-qm",
            "a",
        ],
    ] {
        let status = support::fixture_git(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdout(Stdio::null())
            .status()
            .expect("git runs");
        assert!(status.success(), "git {args:?}");
    }
}

/// Milliseconds from the final key to the first and last frames before the window settles.
#[derive(Debug)]
struct Open {
    app: f64,
    external: Option<f64>,
    settled: f64,
    later: usize,
}

fn open_card(keyboard: &mut Keyboard, gui: &mut Gui) -> Open {
    keyboard.keys("C-x").expect("C-x is typed");
    thread::sleep(Duration::from_millis(100));
    let before = gui.probe().len();
    let external = keyboard.measure("b").expect("b is measured");
    let lines = gui
        .wait_quiet(Duration::from_millis(300), Duration::from_secs(10))
        .expect("the card settles");
    let lines = &lines[before..];
    // The final key's timing comes last, even when the prefix shares its frame.
    let key = lines
        .iter()
        .rposition(|l| l.starts_with("key-to-present "))
        .expect("the card's frame is presented");
    let app = values(&lines[key..=key], "key-to-present ")[0] / 1e3;
    let frame_at = |line: &String| {
        let rest = line.strip_prefix("frame ")?;
        rest.split(' ').nth(1)?.parse::<f64>().ok()
    };
    let first = lines[..key]
        .iter()
        .rev()
        .find_map(frame_at)
        .expect("the key's frame");
    let later: Vec<f64> = lines[key..].iter().filter_map(frame_at).collect();
    let settled = app + later.last().map_or(0.0, |last| (last - first) / 1e3);
    keyboard.keys("C-g").expect("C-g closes the card");
    gui.wait_quiet(Duration::from_millis(300), Duration::from_secs(10))
        .expect("the card closes");
    Open {
        app,
        external: external.first().copied().flatten().map(|p| p.ms),
        settled,
        later: later.len(),
    }
}

#[test]
#[ignore = "bench: needs sway; run by `cargo xtask bench --report B7`"]
fn b7_cg_visible() {
    let Some((_private, _sway, mut keyboard, mut gui)) = session("b7", SPIN_LUA, &[], &[]) else {
        return;
    };
    for trial in 1..=B7_TRIALS {
        // Replace the previous interrupt message before each trial. An identical frame would
        // never be presented.
        let presented = values(&gui.probe(), "key-to-present ").len();
        keyboard.keys("<f6>").expect("<f6> shows the trial");
        gui.wait_for(Duration::from_secs(5), |l| {
            values(l, "key-to-present ").len() > presented
        })
        .expect("the trial's message is presented");
        keyboard.keys("<f5>").expect("<f5> starts the runaway command");
        thread::sleep(Duration::from_millis(100));
        keyboard.keys("C-g").expect("C-g is typed");
        gui.wait_for(Duration::from_secs(5), |l| {
            values(l, "cg-visible ").len() >= trial
        })
        .expect("the interrupt is presented");
    }
    let samples: Vec<f64> = values(&gui.probe(), "cg-visible ")
        .into_iter()
        .map(|us| us / 1e3)
        .collect();
    bench_report("B7", "cg_visible_p50", percentile(&samples, 50.0), "ms");
    quit(&mut keyboard, &mut gui, false);
}

#[test]
#[ignore = "bench: needs sway; run by `cargo xtask bench --report B8`"]
fn b8_first_frame() {
    if let Some(tool) = bench_missing() {
        eprintln!("bench b8: not measured: no {tool}");
        return;
    }
    let private = Private::new("b8").expect("a private directory");
    private.with_area_keys().expect("settings.toml is written");
    private
        .without_exit_confirmation()
        .expect("settings.toml is written");
    let sway = Sway::start(&private).expect("a private sway");
    let mut cached = Vec::new();
    for start in 0..B8_STARTS {
        let mut gui = Gui::start(&sway, &private, &[], &[]).expect("ned-editor starts");
        let lines = gui
            .wait_for(Duration::from_secs(30), |l| {
                has(l, "first-frame") && has(l, "startup-done")
            })
            .expect("the first frame");
        sway.close_focused(&private).expect("the window closes");
        let status = gui.wait_exit(Duration::from_secs(10)).expect("ned-editor exits");
        assert!(status.success(), "a clean exit: {status}");
        if start > 0 {
            cached.extend(values(&lines, "first-frame "));
        }
    }
    bench_report("B8", "first_frame", percentile(&cached, 50.0), "ms");
}

/// Measure even if the threads stay busy past `B14_SETTLE_LIMIT`.
fn settle_threads(pid: u32) {
    let deadline = Instant::now() + B14_SETTLE_LIMIT;
    while Instant::now() < deadline {
        let before = wakeups(pid);
        thread::sleep(B14_SETTLED);
        if wakeups(pid) == before {
            return;
        }
    }
}

/// Count each context switch of the UI or core thread as one wakeup.
fn wakeups(pid: u32) -> u64 {
    let threads = threads_of(pid).expect("the threads of ned-editor");
    let switches = |found: Option<&ned_platform::test_tools::ThreadCounts>, what: &str| {
        found.unwrap_or_else(|| panic!("the {what} thread")).switches
    };
    switches(threads.iter().find(|t| t.main), "UI")
        + switches(threads.iter().find(|t| t.name == CORE_THREAD), "core")
}

#[test]
#[ignore = "bench: needs sway; run by `cargo xtask bench --report B14`"]
fn b14_idle() {
    let Some((_private, _sway, mut keyboard, mut gui)) = session("b14", "", &[], &[]) else {
        return;
    };
    settle_threads(gui.pid());
    let (drawn, woken) = (frames(&gui.probe()), wakeups(gui.pid()));
    thread::sleep(B14_IDLE);
    let woke = wakeups(gui.pid()) - woken;
    let idle_frames = frames(&gui.probe()) - drawn;
    bench_report("B14", "idle_frames", idle_frames as f64, "frames");
    bench_report("B14", "idle_wakeups", woke as f64, "wakeups");
    quit(&mut keyboard, &mut gui, false);
}

#[test]
#[ignore = "bench: needs sway; run by `cargo xtask bench --report B37`"]
fn b37_idle_rss() {
    if let Some(tool) = bench_missing() {
        eprintln!("bench b37: not measured: no {tool}");
        return;
    }
    let private = Private::new("b37").expect("a private directory");
    private.with_area_keys().expect("settings.toml is written");
    private
        .without_exit_confirmation()
        .expect("settings.toml is written");
    let sway = Sway::start(&private).expect("a private sway");
    // The first start populates the Vulkan driver cache for the measured run.
    for measured in [false, true] {
        let mut gui = Gui::start(&sway, &private, &[], &[]).expect("ned-editor starts");
        gui.wait_for(Duration::from_secs(30), |l| {
            has(l, "first-frame") && has(l, "startup-done")
        })
        .expect("the first frame");
        if measured {
            gui.wait_quiet(Duration::from_millis(300), Duration::from_secs(10))
                .expect("the window settles");
            thread::sleep(B37_IDLE);
            let rss = resident_bytes_of(gui.pid()).expect("the resident memory of ned-editor");
            bench_report("B37", "idle_rss", rss as f64 / 1e6, "MB");
        }
        sway.close_focused(&private).expect("the window closes");
        let status = gui.wait_exit(Duration::from_secs(10)).expect("ned-editor exits");
        assert!(status.success(), "a clean exit: {status}");
    }
}

/// Limit the wait for the next refresh to 4.2 ms.
const B50_HZ: u32 = 240;

const EMACS_COMMIT: &str = "c8f3f09";

/// Copy packages and caches to avoid compiling or downloading during startup.
const EMACS_KEPT: [&str; 3] = ["elpa", "var/eln-cache", "var/treesit"];

/// Allow the language server time for its first parse.
const B50_SETTLE_MS: u64 = 5_000;

const B50_CYCLES: usize = 8;
const B50_WARMUP: usize = 20;

const XDISP_ANCHOR: &str = "\nredisplay_internal (void)\n{\n";

const B50_NED_LUA: &str = r#"
ned.opt.keys.scheme = "ned-adv360"
ned.lsp.enable(true)
ned.on("startup.done", function()
  ned.spawn(function()
    local view = ned.window.current()
    local buf = ned.buffer.visit("@FILE@")
    view:set_buffer(buf)
    local at = buf:pos({ line = @LINE@, col = #buf:line(@LINE@), unit = "byte" })
    buf:insert(at, "\n")
    view:set_selections({ at + 1 })
    ned.modal.enter("insert", buf)
    repeat
      ned.sleep(250)
      local server = ned.lsp.server(buf)
    until server and server.status == "running"
    ned.sleep(@SETTLE@)
    ned.fs.write("@READY@", "ok\n")
  end)
end)
"#;

/// `ned-bench-quit` lets Emacs reap its server and searches so their CPU time counts.
const B50_EMACS_EL: &str = r#";;; b50.el --- B50's setup of the user's Emacs  -*- lexical-binding: t -*-
(defvar ned-bench-buffer (current-buffer))
(defvar ned-bench-window (selected-window))

(defun ned-bench--touch (var)
  (with-temp-file (getenv var) (insert "ok\n")))

(customize-set-variable 'adh-use-lsp t)
(goto-char (point-min))
(forward-line (1- (string-to-number (getenv "NED_BENCH_LINE"))))
(end-of-line)
(newline)
(when (fboundp 'meow-insert-mode) (meow-insert-mode 1))

(run-at-time 1 nil #'ned-bench--touch "NED_BENCH_STARTED")
(let ((since nil) (timer nil))
  (setq timer
        (run-at-time
         1 0.25
         (lambda ()
           (with-current-buffer ned-bench-buffer
             (when (and (fboundp 'eglot-current-server) (eglot-current-server))
               (setq since (or since (float-time)))
               (when (> (- (float-time) since) (/ (string-to-number (getenv "NED_BENCH_SETTLE")) 1000.0))
                 (cancel-timer timer)
                 (ned-bench--touch "NED_BENCH_READY"))))))))

(defun ned-bench-load ()
  "Start B1's grep of the corpus and the reparse of the large file beside the typed window."
  (interactive)
  (let ((default-directory (file-name-as-directory (getenv "NED_BENCH_CORPUS")))
        (shell-file-name "/bin/sh"))
    (compilation-start (getenv "NED_BENCH_GREP") 'grep-mode))
  (let ((reparsed (find-file-noselect (getenv "NED_BENCH_REPARSED")))
        (braced nil))
    (set-window-buffer (split-window ned-bench-window nil 'right) reparsed)
    (run-at-time 0.4 0.4
                 (lambda ()
                   (with-current-buffer reparsed
                     (save-excursion
                       (goto-char (point-min))
                       (if braced (delete-char 2) (insert "{\n"))))
                   (setq braced (not braced)))))
  (select-window ned-bench-window))

(defun ned-bench-picker ()
  "Open B1's picker search, change its input every 400 ms, and give the keys back to the typed window."
  (interactive)
  (minibuffer-with-setup-hook
      (lambda ()
        (let ((input (current-buffer)) (longer nil))
          (run-at-time 0.4 0.4
                       (lambda ()
                         (when (buffer-live-p input)
                           (with-current-buffer input
                             (save-excursion
                               (goto-char (point-max))
                               (if longer (delete-char -1) (insert "e"))))
                           (setq longer (not longer)))))
          (run-at-time 0.3 nil
                       (lambda ()
                         (select-window ned-bench-window)
                         (ned-bench--touch "NED_BENCH_LOADED")))))
    (consult-ripgrep (getenv "NED_BENCH_CORPUS") (getenv "NED_BENCH_PICKER"))))

(defun ned-bench-quit ()
  "End Emacs once its processes are gone and reaped, so their CPU time is the bench's."
  (interactive)
  (ignore-errors (eglot-shutdown-all))
  (dolist (process (process-list))
    (ignore-errors (delete-process process)))
  (sleep-for 1)
  (kill-emacs 0))

(global-set-key (kbd "<f7>") #'ned-bench-load)
(global-set-key (kbd "<f9>") #'ned-bench-picker)
(global-set-key (kbd "<f10>") #'ned-bench-quit)
"#;

#[test]
#[ignore = "bench: needs sway, Emacs and the user's configuration; run by `cargo xtask bench --report B50`"]
fn b50_typing_beside_emacs() {
    typing_beside_emacs(false);
}

#[test]
#[ignore = "bench: needs sway, Emacs and the user's configuration; run by `cargo xtask bench --report B50`"]
fn b50_typing_beside_emacs_loaded_all_cores() {
    typing_beside_emacs(true);
}

/// Compare both editors with the same external probe, from key press to visible change.
fn typing_beside_emacs(loaded: bool) {
    let what = if loaded { "b50-loaded" } else { "b50" };
    let emacs_d = env::var_os("NED_BENCH_EMACS_D")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| Path::new(&home).join(".emacs.d")));
    let missing = missing_tool()
        .map(str::to_owned)
        .or_else(|| {
            ["emacs", "clangd", "rg", "git"]
                .into_iter()
                .find(|tool| !on_path(tool))
                .map(str::to_owned)
        })
        .or_else(|| match &emacs_d {
            Some(dir) if dir.join(".git").exists() => None,
            _ => Some("the user's Emacs configuration (NED_BENCH_EMACS_D)".to_owned()),
        });
    if let Some(missing) = missing {
        eprintln!("bench {what}: not measured: {missing} is not available");
        return;
    }
    let emacs_d = emacs_d.expect("checked above");
    let private = Private::new(what).expect("a private directory");
    let (source, line, real) = xdisp_source();
    private.file("xdisp.c", &source).expect("xdisp.c is written");
    private
        .file(".project", "")
        .expect("the project marker is written");
    let load = loaded.then(|| write_load(&private));
    let home = emacs_home(&private, &emacs_d).expect("the configuration is copied");
    let sway = Sway::start_at(&private, B50_HZ).expect("a private sway");
    let mut keyboard = Keyboard::start(&sway, &private).expect("the virtual keyboard registers");
    keyboard.pace(B1_PACE_MS).expect("the pace is set");
    eprintln!(
        "bench {what}: typing in {} xdisp.c ({} lines) below line {line}, output at {B50_HZ} Hz",
        if real { "the real" } else { "a generated" },
        source.lines().count()
    );

    let (ned, app) = ned_typing(&private, &sway, &mut keyboard, line, load.as_ref());
    let emacs = emacs_typing(&private, &sway, &mut keyboard, &home, line, load.as_ref());

    let suffix = if loaded { "_loaded" } else { "" };
    let (ned_p50, emacs_p50) = (percentile(&ned, 50.0), percentile(&emacs, 50.0));
    bench_report("B50", &format!("ned{suffix}_p50"), ned_p50, "ms");
    bench_report("B50", &format!("ned{suffix}_p99"), percentile(&ned, 99.0), "ms");
    bench_report(
        "B50",
        &format!("ned{suffix}_app_p50"),
        percentile(&app, 50.0),
        "ms",
    );
    bench_report("B50", &format!("emacs{suffix}_p50"), emacs_p50, "ms");
    bench_report(
        "B50",
        &format!("emacs{suffix}_p99"),
        percentile(&emacs, 99.0),
        "ms",
    );
    bench_report(
        "B50",
        &format!("ned_over_emacs{suffix}_p50"),
        ned_p50 / emacs_p50,
        "x",
    );
}

/// Pair insertions with deletions to keep the line short.
fn b50_keys() -> String {
    let cycle = "a b c d e f g h i j DEL DEL DEL DEL DEL DEL DEL DEL DEL DEL";
    [cycle; B50_CYCLES].join(" ")
}

fn xdisp_source() -> (String, usize, bool) {
    let path = env::var_os("NED_BENCH_XDISP")
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace().join("../emacs/src/xdisp.c"));
    if let Ok(text) = fs::read_to_string(&path)
        && let Some(at) = text.find(XDISP_ANCHOR)
    {
        let line = text[..at + XDISP_ANCHOR.len()].lines().count();
        return (text, line, true);
    }
    (c_source(40_000), 20_000, false)
}

struct Load {
    corpus: PathBuf,
    reparsed: PathBuf,
    running: PathBuf,
}

fn write_load(private: &Private) -> Load {
    let load = Load {
        corpus: private.project().join("tree"),
        reparsed: private.project().join("reparsed.c"),
        running: private.root().join("load-running"),
    };
    fs::create_dir_all(&load.corpus).expect("the corpus directory");
    let source = corpus_source(CORPUS_ITERATIONS);
    for n in 0..CORPUS_FILES {
        fs::write(load.corpus.join(format!("f{n:03}.c")), &source).expect("a corpus file is written");
    }
    fs::write(&load.reparsed, c_source(REPARSED_ITERATIONS)).expect("the reparsed file is written");
    load
}

fn grep_loop() -> String {
    format!(
        "i=0; while [ $i -lt {GREP_ROUNDS} ]; do rg --line-number --no-heading --color=never {CORPUS_WORD}; \
         sleep {GREP_PAUSE_S}; i=$((i+1)); done"
    )
}

fn ned_typing(
    private: &Private,
    sway: &Sway,
    keyboard: &mut Keyboard,
    line: usize,
    load: Option<&Load>,
) -> (Vec<f64>, Vec<f64>) {
    let ready = private.root().join("ned-ready");
    let mut init = B50_NED_LUA
        .replace("@FILE@", &private.project().join("xdisp.c").to_string_lossy())
        .replace("@LINE@", &line.to_string())
        .replace("@SETTLE@", &B50_SETTLE_MS.to_string())
        .replace("@READY@", &ready.to_string_lossy());
    if let Some(load) = load {
        init.push_str(&load_lua(load));
    }
    private.init_lua(&init).expect("init.lua is written");
    let mut gui = Gui::start(sway, private, &["xdisp.c"], &[]).expect("ned-editor starts");
    gui.wait_for(Duration::from_secs(30), |l| {
        has(l, "startup-done") && has(l, "first-frame")
    })
    .expect("the editor starts");
    wait_file(&ready, Duration::from_secs(120)).expect("clangd serves xdisp.c in ned");
    if let Some(load) = load {
        keyboard.keys("<f7>").expect("<f7> starts the load");
        wait_file(&load.running, Duration::from_secs(30)).expect("the load runs");
        keyboard.keys("<f9>").expect("<f9> opens the picker");
        keyboard
            .type_text(PICKER_INPUT)
            .expect("the picker's input is typed");
        keyboard.keys("<f8>").expect("<f8> leaves the picker open");
        thread::sleep(LOAD_RAMP);
    }
    gui.wait_quiet(Duration::from_millis(300), Duration::from_secs(10))
        .ok();
    let before = values(&gui.probe(), "key-to-present ").len();
    let measured = keyboard.measure(&b50_keys()).expect("the keys are measured");
    let keys = measured.len();
    let lines = gui
        .wait_for(Duration::from_secs(10), |l| {
            values(l, "key-to-present ").len() >= before + keys
        })
        .unwrap_or_else(|_| gui.probe());
    let app: Vec<f64> = values(&lines, "key-to-present ")
        .into_iter()
        .skip(before + B50_WARMUP)
        .map(|us| us / 1e3)
        .collect();
    gui.signal("TERM").expect("SIGTERM is sent");
    let status = gui
        .wait_exit(Duration::from_secs(10))
        .expect("SIGTERM ends ned-editor");
    assert!(status.success(), "a clean exit: {status}");
    (counted("ned", &measured), app)
}

fn emacs_typing(
    private: &Private,
    sway: &Sway,
    keyboard: &mut Keyboard,
    home: &Path,
    line: usize,
    load: Option<&Load>,
) -> Vec<f64> {
    let setup = private.root().join("b50.el");
    fs::write(&setup, B50_EMACS_EL).expect("the setup is written");
    let marker = |name: &str| private.root().join(format!("emacs-{name}"));
    let mut cmd = Command::new("emacs");
    sway.client(private, &mut cmd);
    cmd.arg("xdisp.c")
        .arg("-l")
        .arg(&setup)
        .current_dir(private.project())
        .env("HOME", home)
        .env("GDK_BACKEND", "wayland")
        .env("NO_AT_BRIDGE", "1")
        .env("NED_BENCH_LINE", line.to_string())
        .env("NED_BENCH_SETTLE", B50_SETTLE_MS.to_string())
        .env("NED_BENCH_GREP", grep_loop())
        .env("NED_BENCH_PICKER", PICKER_INPUT)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for name in ["started", "ready", "loaded"] {
        cmd.env(format!("NED_BENCH_{}", name.to_uppercase()), marker(name));
    }
    if let Some(load) = load {
        cmd.env("NED_BENCH_CORPUS", &load.corpus)
            .env("NED_BENCH_REPARSED", &load.reparsed);
    }
    let mut emacs = Ended(cmd.spawn().expect("emacs starts"));
    wait_file(&marker("started"), Duration::from_secs(60)).expect("emacs starts");
    // A command lets eglot connect (`eglot-ensure` waits for one).
    keyboard.keys("C-l").expect("C-l is typed");
    wait_file(&marker("ready"), Duration::from_secs(120)).expect("clangd serves xdisp.c in Emacs");
    if load.is_some() {
        keyboard.keys("<f7>").expect("<f7> starts the load");
        thread::sleep(Duration::from_millis(500));
        keyboard.keys("<f9>").expect("<f9> opens the picker");
        wait_file(&marker("loaded"), Duration::from_secs(30)).expect("the picker opens");
        thread::sleep(LOAD_RAMP);
    }
    let measured = keyboard.measure(&b50_keys()).expect("the keys are measured");
    keyboard.keys("<f10>").expect("<f10> ends Emacs");
    emacs.wait(Duration::from_secs(20));
    counted("emacs", &measured)
}

struct Ended(std::process::Child);

impl Ended {
    fn wait(&mut self, limit: Duration) {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.0.try_wait() {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        self.end();
    }

    fn end(&mut self) {
        let _ = Command::new("kill")
            .args(["-TERM", &self.0.id().to_string()])
            .status();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.0.try_wait() {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for Ended {
    fn drop(&mut self) {
        if let Ok(None) = self.0.try_wait() {
            self.end();
        }
    }
}

fn counted(editor: &str, measured: &[Option<Presented>]) -> Vec<f64> {
    let kept: Vec<f64> = measured.iter().skip(B50_WARMUP).flatten().map(|p| p.ms).collect();
    let missed = measured.len().saturating_sub(B50_WARMUP) - kept.len();
    eprintln!(
        "bench b50 {editor}: {} keys timed, {missed} without a frame of their own",
        kept.len()
    );
    kept
}

/// Use a private home so Emacs never sees the real one.
fn emacs_home(private: &Private, emacs_d: &Path) -> io::Result<PathBuf> {
    let home = private.root().join("emacs-home");
    let config = home.join(".emacs.d");
    fs::create_dir_all(config.join("var"))?;
    let mut archive = support::fixture_git(emacs_d)
        .args(["archive", EMACS_COMMIT])
        .stdout(Stdio::piped())
        .spawn()?;
    let tar = archive
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("no archive"))?;
    let untarred = Command::new("tar")
        .arg("-x")
        .arg("-C")
        .arg(&config)
        .stdin(tar)
        .status()?;
    if !archive.wait()?.success() || !untarred.success() {
        return Err(io::Error::other(format!("git archive {EMACS_COMMIT} failed")));
    }
    for kept in EMACS_KEPT {
        let from = emacs_d.join(kept);
        if from.exists() {
            let status = Command::new("cp")
                .args(["-r", "--reflink=auto"])
                .arg(&from)
                .arg(config.join(kept))
                .status()?;
            if !status.success() {
                return Err(io::Error::other(format!("cannot copy {}", from.display())));
            }
        }
    }
    fs::write(
        home.join("PROVENANCE"),
        format!(
            "{}: git archive {EMACS_COMMIT}, with {} copied\n",
            emacs_d.display(),
            EMACS_KEPT.join(", ")
        ),
    )?;
    Ok(home)
}

fn wait_file(path: &Path, limit: Duration) -> io::Result<()> {
    let deadline = Instant::now() + limit;
    while !path.exists() {
        if Instant::now() > deadline {
            return Err(io::Error::other(format!(
                "no {} within {limit:?}",
                path.display()
            )));
        }
        thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}
