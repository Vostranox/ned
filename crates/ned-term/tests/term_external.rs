// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::time::Duration;

use ned_app::headless::{Harness, HarnessOpts, ext};
use ned_core::OwnerClass;
use ned_lua::{UnitOptions, unit};

const LIMIT: Duration = Duration::from_secs(10);

fn configured(config: &str) -> Harness {
    let h = Harness::new(HarnessOpts {
        services: ext::services("proc"),
        ..HarnessOpts::default()
    })
    .expect("a harness");
    let opts = UnitOptions {
        startup: false,
        class: OwnerClass::User,
        ..UnitOptions::startup()
    };
    let report = unit::run_source(h.core(), "init.lua", config.as_bytes(), &opts);
    assert!(report.ok(), "{:?}", report.lines());
    h
}

fn jobs(h: &Harness) -> usize {
    h.core().services().jobs.list().len()
}

#[test]
fn a_helper_that_reads_only_a_prefix_cannot_report_the_region_sent() {
    let mut h = configured(&format!(
        r#"
        ned.opt.terminal.external = {{ send = {{ [[{}]], "-c", "dd bs=1 count=1 of=prefix 2>/dev/null" }} }}
        ned.opt.terminal.target = "external"
        ned.keymap.set("global", "<f5>", "terminal.send_region")
        "#,
        ned_platform::test_tools::posix_sh().to_string_lossy()
    ));
    let text = "x".repeat(4 * 1024 * 1024);
    h.update(|cx| {
        let b = cx.editor().buffers.by_name("scratch").expect("scratch");
        cx.edit(b)
            .and_then(|mut tx| tx.insert(0, &text))
            .expect("large line");
    });
    h.record_screens();
    h.keys("<f5>");
    h.wait_for(
        |h| {
            h.echo()
                .is_some_and(|s| s.contains("terminal.external") || s.contains("Sent "))
        },
        LIMIT,
    )
    .expect("send finished");
    assert_eq!(h.fixture().read("prefix").expect("helper read one byte").len(), 1);
    assert_eq!(
        h.echo().as_deref(),
        Some("terminal.external's send: the job has exited")
    );
    assert!(h.screens().iter().all(|screen| !screen.contains("Sent 1 line")));
}

#[test]
fn a_folder_name_that_would_act_as_keys_is_not_typed_outside() {
    if !ned_platform::test_tools::unix_only("Windows allows no control characters in file names.") {
        return;
    }
    let mut h = configured(
        r#"
        ned.opt.terminal.external = {
          cd = { "/bin/sh", "-c", "touch started" }, send = { "/bin/sh", "-c", "touch started; cat" },
        }
        ned.opt.terminal.target = "external"
        ned.keymap.set("global", "<f5>", function()
          local folder = ned.buffer.current().dir .. "/x\21touch marker\n"
          ned.spawn(function() ned.command.run("terminal.cd", { folder }) end)
        end)
        ned.keymap.set("global", "<f6>", "terminal.send_region")
        "#,
    );
    let name = "x\u{15}touch marker\n";
    let folder = h.fixture().dir().join(name);
    #[expect(
        clippy::disallowed_methods,
        reason = "the test makes the folder before ned looks at it"
    )]
    std::fs::create_dir(&folder).expect("a folder");
    h.fixture()
        .write(&format!("{name}/a.sh"), "echo hi\n")
        .expect("a file in it");
    let refusal = "That directory cannot be typed at a shell prompt";
    h.keys("<f5>");
    let refused = h.wait_for(|h| h.echo().is_some_and(|s| s.ends_with(refusal)), LIMIT);
    assert!(refused.is_ok(), "terminal.cd: {:?}", h.echo());
    h.update(|cx| {
        let ed = cx.editor();
        let b = ed.buffers.by_name("scratch").expect("scratch");
        cx.edit(b)
            .and_then(|mut tx| tx.insert(0, "echo hi"))
            .expect("a line");
        let ed = cx.editor();
        ed.buffers.get_mut(b).expect("scratch").dir = folder.clone();
        ed.message("");
    });
    h.keys("<f6>");
    let refused = h.wait_for(|h| h.echo().is_some_and(|s| s.ends_with(refusal)), LIMIT);
    assert!(refused.is_ok(), "terminal.send_region: {:?}", h.echo());
    assert_eq!(jobs(&h), 0);
    for name in ["started", "marker"] {
        assert!(h.fixture().read(name).is_none(), "{name}");
    }
}

#[test]
fn c_g_stops_a_program_that_hangs() {
    let sleep = ned_platform::test_tools::posix_tool("sleep");
    let mut h = configured(&format!(
        r#"
        ned.opt.terminal.external = {{ screen = {{ [[{}]], "60" }} }}
        ned.opt.terminal.target = "external"
        ned.keymap.set("global", "<f5>", "terminal.insert_screen")
        "#,
        sleep.to_string_lossy()
    ));
    // The harness's manual clock stays still, so the command keeps the keys.
    h.keys("<f5>");
    h.wait_for(|h| jobs(h) == 1, LIMIT).expect("the program runs");
    h.interrupt();
    h.wait_for(|h| jobs(h) == 0, LIMIT).expect("the program ends");
    assert_eq!(h.echo().as_deref(), Some("Cancelled"));
    assert_eq!(h.buffer("scratch"), "", "nothing inserted");
}

#[test]
fn quit_after_the_gate_opens_prevents_a_late_history_insert() {
    let mut h = configured(&format!(
        r#"
        ned.opt.terminal.external = {{ history = {{ [[{}]], "-c",
          "while [ ! -e go ]; do sleep 0.02; done; printf history" }} }}
        ned.opt.terminal.target = "external"
        ned.keymap.set("global", "<f5>", "terminal.insert_history")
        "#,
        ned_platform::test_tools::posix_sh().to_string_lossy()
    ));
    h.keys("<f5>");
    h.wait_for(|h| jobs(h) == 1, LIMIT).expect("the helper runs");
    h.advance(Duration::from_secs(1));
    assert!(h.core().activity().gate_open);
    assert_eq!(jobs(&h), 1);
    h.interrupt();
    h.fixture().write("go", "").expect("release the helper");
    h.wait_for(|h| jobs(h) == 0 && h.core().activity().gate_idle, LIMIT)
        .expect("the capture finished");
    assert_eq!(h.buffer("scratch"), "", "nothing inserted");
}
