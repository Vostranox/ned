// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Keep this test in its own process. The WSL stand-in and cached default distribution
//! are both process-wide.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::path::Path;
use std::time::Duration;

use ned_app::headless::{Harness, HarnessOpts, ext};
use ned_compile::request::CompileRequest;
use ned_compile::run;
use ned_core::keymap::Binding;
use ned_core::{CommandDef, Handler, InputGate, OwnerClass, Registrar};
use ned_lua::Vm;
use ned_platform::remote::wsl::{self, Feature};
use ned_platform::test_tools::FakeWsl;

const LIMIT: Duration = Duration::from_secs(20);
const BUFFER: &str = "compile";
const FOLDER: &str = "/wsl:ned-test-none:/work";

fn lua(h: &mut Harness, source: &str) {
    let source = source.to_owned();
    h.run("wsl.lua", move |core| async move {
        let vm = Vm::of(&core).expect("the editor has a VM");
        vm.eval(&core, "wsl.lua", &source).map(drop)
    })
    .expect("the evaluation ran")
    .unwrap_or_else(|err| panic!("{err}"));
}

fn output(h: &Harness) -> Option<String> {
    h.core()
        .read(|r| {
            let ed = r.editor();
            let text = ed.buffers.get(ed.buffers.by_name(BUFFER)?)?.text();
            Some(text.slice(0..text.len()).to_string())
        })
        .expect("the editor is free")
}

#[test]
fn a_plain_wsl_line_waits_for_the_default_distribution_off_the_core() {
    let hung = FakeWsl::hanging("wsl-compile").expect("a stand-in");
    let mut h = Harness::new(HarnessOpts {
        services: ext::services("compile"),
        ..HarnessOpts::default()
    })
    .expect("a harness");

    let dir = Path::new(FOLDER);
    assert!(wsl::line_needs_default(Feature::Compile, dir, "wsl make"));
    assert!(!wsl::line_needs_default(
        Feature::Compile,
        dir,
        "wsl -d Debian make"
    ));
    assert!(!wsl::line_needs_default(Feature::Compile, dir, "echo wsl"));
    assert!(!wsl::line_needs_default(Feature::Git, dir, "wsl make"));
    assert!(!wsl::line_needs_default(
        Feature::Compile,
        h.fixture().dir(),
        "wsl make"
    ));

    // Start through the input gate without first asking the fake distribution for its project.
    h.update(|cx| {
        let ed = cx.editor();
        let unit = ed.units.open("test");
        let mut reg = Registrar::new(ed, unit, OwnerClass::User);
        let handler = Handler::Async(|core, _, _| {
            Box::pin(async move {
                let request = CompileRequest::new("wsl make", FOLDER.into(), BUFFER);
                run::start(&core, request, None).await.map(drop)
            })
        });
        reg.command(CommandDef::anywhere("test.compile", "Compile in WSL.", handler))
            .expect("the command registers");
        reg.bind("global", "<f5>", Binding::command("test.compile"))
            .expect("the key binds");
    });
    h.record_screens().keys("<f5>");
    h.wait_for(|_| hung.is_running(), LIMIT).expect("wsl.exe runs");
    h.advance(Duration::from_millis(u64::from(InputGate::GATE_MS)));
    h.keys("x");
    assert_eq!(
        h.buffer("scratch"),
        "x",
        "the editor accepts input during the lookup"
    );
    assert!(
        h.screens()
            .iter()
            .all(|s| !s.contains("Checking WSL distributions"))
    );
    assert_eq!(output(&h), None);
    h.interrupt();
    h.wait_for(|_| !hung.is_running(), LIMIT)
        .expect("quit still stops the lookup after the gate opens");
    assert_eq!(output(&h), None);

    // The stand-in lists distributions only. The fake folder has no project.
    h.update(|cx| cx.editor().projects.insert(dir.to_owned(), None));
    let run = format!("ned.compile.run {{ command = 'wsl make', cwd = '{FOLDER}', buffer = '{BUFFER}' }}");
    lua(&mut h, &run);
    h.wait_for(|_| hung.is_running(), LIMIT).expect("wsl.exe runs");
    assert_eq!(hung.runs(), 2);
    h.interrupt();
    h.wait_for(|_| !hung.is_running(), LIMIT)
        .expect("quit stops the script's run too");
    assert_eq!(output(&h), None);

    let known = FakeWsl::listing("wsl-default", &["Arch", "Debian"]).expect("a stand-in");
    let hint = "wsl runs Arch (WSL's default); this folder is in ned-test-none: use wsl -d ned-test-none\n";
    for _ in 0..2 {
        lua(&mut h, &run);
        h.wait_for(|h| output(h).is_some_and(|text| text.starts_with(hint)), LIMIT)
            .expect("the first line names the default distribution");
        h.update(|cx| {
            let b = cx.editor().buffers.by_name(BUFFER).expect("the output");
            cx.editor().kill_buffer(b);
        });
    }
    assert_eq!(known.runs(), 1, "looked up once");
    assert!(!wsl::line_needs_default(Feature::Compile, dir, "wsl make"));
}
