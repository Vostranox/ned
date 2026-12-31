// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! B47 measures typing while a grammar repeatedly rebuilds in the background.
//! The test thread acts as the UI, so latency ends at the published snapshot.
//! In release builds, stalls include batches and task polls over 16 ms and apply calls over 4 ms.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod support;

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use ned_app::runtime::StartupPlan;
use ned_base::budget::bench_report;
use ned_display::Snapshot;
use support::core::{CoreUi, buffer_text, confirm_exit, echo_text, real_services, shown_buffer};
use support::{Private, percentile};

const KEYS: usize = 200;
const WARMUP: usize = 10;
const PACE: Duration = Duration::from_millis(30);
const C_LINES: usize = 3_000;

fn c_source(lines: usize) -> String {
    let mut text = String::from("#include <stdio.h>\n\n");
    let mut n = 0;
    while text.lines().count() < lines {
        text.push_str(&format!(
            "/* Function {n}. */\nstatic int f{n}(int x)\n{{\n    int s = 0;\n    for (int i = 0; i < x; i++)\n        s += i * {n};\n    return s;\n}}\n\n"
        ));
        n += 1;
    }
    text
}

/// Runs git on the fixture repository only, with a fixed date, so the same files make the same commit.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = support::fixture_git(dir)
        .args(["-c", "user.name=ned", "-c", "user.email=ned@invalid"])
        .args(args)
        .env("GIT_AUTHOR_DATE", "2026-11-02T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-11-02T00:00:00Z")
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn commonlisp_repository(root: &Path) -> (String, String) {
    let repo = root.join("repos").join("commonlisp");
    let grammar = support::workspace().join("tests/data/grammars/commonlisp");
    fs::create_dir_all(repo.join("src/tree_sitter")).expect("the repository directory");
    for file in [
        "src/parser.c",
        "src/tree_sitter/parser.h",
        "src/tree_sitter/alloc.h",
        "src/tree_sitter/array.h",
    ] {
        fs::copy(grammar.join(file), repo.join(file)).expect("a test grammar file copies");
    }
    git(&repo, &["init", "--quiet"]);
    git(&repo, &["add", "--all"]);
    git(&repo, &["commit", "--quiet", "-m", "commonlisp"]);
    (
        format!("file://{}", repo.display()),
        git(&repo, &["rev-parse", "HEAD"]),
    )
}

fn messages(core: &CoreUi, prefix: &str) -> usize {
    core.rescued("Messages")
        .unwrap_or_default()
        .lines()
        .filter(|line| line.starts_with(prefix))
        .count()
}

const STALLS: &str = "b47 stalls ";

fn stalls(core: &mut CoreUi) -> u64 {
    let before = messages(core, STALLS);
    let seq = core.keys("<f6>");
    core.wait(|s| s.input_seq >= seq);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let log = core.rescued("Messages").unwrap_or_default();
        let counts: Vec<&str> = log.lines().filter_map(|l| l.strip_prefix(STALLS)).collect();
        if counts.len() > before {
            return counts
                .last()
                .and_then(|n| n.trim().parse().ok())
                .expect("a stall count");
        }
        assert!(Instant::now() < deadline, "the stall count is reported");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn core_batch_ms(s: &Snapshot) -> f64 {
    s.times.published.saturating_sub(s.times.core_start) as f64 / 1e3
}

fn all_saved(s: &Snapshot) -> bool {
    s.buffers.entries.iter().all(|b| b.path.is_none() || !b.modified)
}

#[test]
#[ignore = "bench: run by `cargo xtask bench --report B47`"]
fn b47_typing_while_a_grammar_builds() {
    let private = Private::new("b47").expect("a private directory");
    // The Emacs scheme starts in a buffer that accepts text.
    private.with_area_keys().expect("settings.toml is written");
    let (url, rev) = commonlisp_repository(private.root());
    let grammars = private.root().join("grammars");
    let lisp = private
        .file("cl.lisp", "(defun area (r)\n  (* pi r r))\n")
        .expect("a fixture");
    private
        .init_lua(&format!(
            r##"
ned.opt.language.auto_install = true
ned.option.set("language.grammar_dir", {grammars:?})
ned.option.set("language.grammar_sources", {{ commonlisp = {{ git = {url:?}, rev = {rev:?} }} }})
-- B1's Lua hook after every edit, plus a mode-line segment showing the edit count.
edits = 0
ned.on("buffer.changed", function() edits = edits + 1 end)
ned.modeline.segment {{
  name = "b47.edits", deps = {{ "command.post" }},
  render = function() return {{ {{ "#" .. edits }} }} end,
}}
-- A Common Lisp buffer, out of sight, that every landing reparses.
ned.spawn(function() ned.buffer.visit({lisp:?}) end)
-- Rebuild the grammar whenever the last build ended (a build in flight refuses), so builds run all along.
b47_rebuilds = ned.timer.every(100, function()
  ned.spawn(function() pcall(ned.command.run, "language.install", {{ "commonlisp" }}) end)
end)
ned.keymap.set("global", "<f5>", "b47.stop")
ned.command.define("b47.stop", {{ doc = "Stop the rebuilds.", run = function() b47_rebuilds:stop() end }})
ned.keymap.set("global", "<f6>", "b47.stalls")
ned.command.define("b47.stalls", {{
  doc = "Show the core's stall count.",
  run = function() ned.message("{STALLS}%d", ned.perf.report().core.stall_count) end,
}})
"##
        ))
        .expect("init.lua is written");
    let c = private.file("xdisp.c", &c_source(C_LINES)).expect("a fixture");
    let plan = StartupPlan {
        files: vec![c.into()],
        ..StartupPlan::default()
    };
    let mut core = CoreUi::start_on(&private, plan, Box::new(|_| {}), real_services());
    core.wait(|s| {
        shown_buffer(s).as_deref() == Some("xdisp.c")
            && buffer_text(s, "xdisp.c").is_some_and(|text| !text.is_empty())
    });
    let seq = core.keys("C-n C-n C-e");
    core.wait(|s| s.input_seq >= seq);

    let (builds_before, stalls_before) = (
        messages(&core, "Built the Common Lisp grammar"),
        stalls(&mut core),
    );
    let (mut publish, mut batch) = (Vec::with_capacity(KEYS), Vec::with_capacity(KEYS));
    let typed: String = "abcdefghij".chars().cycle().take(KEYS).collect();
    for (i, c) in typed.chars().enumerate() {
        let sent = Instant::now();
        let seq = core.type_text(&c.to_string());
        let shown = core.wait(|s| s.input_seq >= seq);
        if i >= WARMUP {
            publish.push(sent.elapsed().as_secs_f64() * 1e3);
            batch.push(core_batch_ms(&shown));
        }
        std::thread::sleep(PACE.saturating_sub(sent.elapsed()));
    }
    let builds = messages(&core, "Built the Common Lisp grammar") - builds_before;
    let stalled = stalls(&mut core) - stalls_before;
    let text = buffer_text(&core.wait(|_| true), "xdisp.c").expect("xdisp.c");
    let line = text.lines().nth(2).expect("a third line");
    assert!(
        line.ends_with(&typed),
        "every key went into xdisp.c's third line: {line:?}"
    );
    bench_report("B47", "key_to_publish_p50", percentile(&publish, 50.0), "ms");
    bench_report("B47", "key_to_publish_p99", percentile(&publish, 99.0), "ms");
    bench_report("B47", "core_batch_p99", percentile(&batch, 99.0), "ms");
    bench_report("B47", "core_stalls", stalled as f64, "stalls");
    bench_report("B47", "builds_while_typing", builds as f64, "builds");
    assert!(builds >= 1, "a build ran while the keys were typed");
    let seq = core.keys("<f5>");
    core.wait(|s| s.input_seq >= seq);
    let deadline = Instant::now() + Duration::from_secs(60);
    while messages(&core, "Fetching and building the Common Lisp grammar")
        > messages(&core, "Built the Common Lisp grammar") + messages(&core, "Cannot install the Common Lisp")
    {
        assert!(Instant::now() < deadline, "the last build lands");
        std::thread::sleep(Duration::from_millis(50));
    }
    // Wait for the asynchronous save so exit skips the modified-buffer prompt.
    let seq = core.keys("C-x C-s");
    core.wait(|s| s.input_seq >= seq && all_saved(s));
    core.close();
    core.wait(|s| echo_text(s).contains(confirm_exit()));
    core.keys("y");
    core.finish();
}
