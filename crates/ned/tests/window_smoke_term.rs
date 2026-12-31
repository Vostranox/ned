// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod support;

use std::fs;
use std::time::Duration;

use support::{Gui, Keyboard, Private, Sway, frames, has, shots_dir, tools_present, wait_for_file};

const QUIET: Duration = Duration::from_millis(300);

#[test]
#[ignore = "needs sway, grim and xkbcli; run by `cargo xtask window-smoke term-echo`"]
fn smoke_term_echo() {
    if !tools_present(&[]) {
        return;
    }
    let private = Private::new("term-echo").expect("a private directory");
    private.with_area_keys().expect("settings.toml is written");
    // Use relative paths to avoid typing machine-specific paths into the shell.
    let project = private.project();
    private
        .init_lua(&format!(
            r#"
ned.env.set("PS1", "$ ")
ned.on("startup.done", function()
  ned.terminal.open {{ cmd = {{ "/bin/sh" }}, cwd = [==[{}]==], name = "smoke", placement = "window" }}
end)
"#,
            project.display()
        ))
        .expect("init.lua is written");
    let out = project.join("echoed");
    let sway = Sway::start(&private).expect("a private sway");
    let mut keyboard = Keyboard::start(&sway, &private).expect("the virtual keyboard registers");
    let mut gui = Gui::start(&sway, &private, &[], &[]).expect("ned-editor starts");
    gui.wait_for(Duration::from_secs(20), |l| {
        has(l, "startup-done") && frames(l) > 0
    })
    .expect("the editor starts");
    gui.wait_quiet(QUIET, Duration::from_secs(5))
        .expect("the terminal is drawn");
    let shots = shots_dir();
    fs::create_dir_all(&shots).expect("the screenshot directory");
    let before = shots.join("term-echo-before.png");
    sway.screenshot(&private, &before).expect("grim");

    keyboard
        .type_text("echo typed-into-the-shell > echoed")
        .expect("the command is typed");
    keyboard.keys("RET").expect("RET is typed");
    let echoed = wait_for_file(&out, Duration::from_secs(10), |text| {
        text == "typed-into-the-shell\n"
    });
    assert!(
        echoed,
        "the shell ran the typed command: {:?}",
        fs::read_to_string(&out)
    );
    gui.wait_quiet(QUIET, Duration::from_secs(5))
        .expect("the echo is drawn");
    let after = shots.join("term-echo-after.png");
    sway.screenshot(&private, &after).expect("grim");
    assert_ne!(
        fs::read(&before).expect("the first screenshot"),
        fs::read(&after).expect("the second screenshot"),
        "the window shows the shell's echo"
    );

    // The recorder asks for key events with kitty's flags.
    let typed = project.join("typed");
    keyboard
        .type_text("stty raw -echo; printf '\\033[>3u'; cat > typed")
        .expect("the recorder is typed");
    keyboard.keys("RET").expect("RET is typed");
    let recorded = |end: &str| {
        assert!(
            wait_for_file(&typed, Duration::from_secs(10), |text| text.ends_with(end)),
            "{end:?} is the last the program got: {:?}",
            fs::read_to_string(&typed)
        );
    };
    recorded("");
    keyboard.keys("a").expect("a is typed");
    recorded("a\x1b[97;1:3u");
    // Change workspace as soon as the recorder sees the press, while the key is still down.
    keyboard.pace(4000).expect("a slow keyboard");
    std::thread::scope(|scope| {
        let held = scope.spawn(|| keyboard.keys("b"));
        recorded("b");
        sway.workspace(&private, "2").expect("another workspace");
        recorded("b\x1b[98;1:3u");
        held.join().expect("the keyboard's thread").expect("b is typed");
    });
    sway.workspace(&private, "1").expect("the window's workspace");
    keyboard.pace(30).expect("a quick keyboard");
    keyboard.keys("c").expect("c is typed");
    // Focus loss already released b. The recorder must see no second release.
    recorded("b\x1b[98;1:3uc\x1b[99;1:3u");

    // SIGTERM runs the exit sequence so the shell's kill policy applies.
    gui.signal("TERM").expect("SIGTERM is sent");
    let status = gui
        .wait_exit(Duration::from_secs(10))
        .expect("SIGTERM ends ned-editor");
    assert!(status.success(), "a clean exit: {status}");
    println!(
        "window-smoke term-echo: ok; screenshots {} and {}",
        before.display(),
        after.display()
    );
}
