// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Large-file benchmarks with the test thread acting as the GUI. Latency ends at the
//! first snapshot showing the key.

#![allow(clippy::expect_used, reason = "a bench stops at its first broken expectation")]

mod support;

#[path = "../../ned-lang/tests/fontify/corpus.rs"]
mod corpus;

use std::fs::File;
use std::io::{BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use ned_app::runtime::{StartupInfo, StartupPlan};
use ned_display::Snapshot;
use support::Private;
use support::core::{CoreUi, echo_text, rows, shown_buffer};

const MB: usize = 1_000_000;

const COLOUR_WAIT: Duration = Duration::from_secs(30);

/// The optional word appears at both ends and only a tree colours it.
fn kinds() -> Vec<(&'static str, &'static str, Option<&'static str>)> {
    vec![
        ("cpp", "big.cpp", Some("return")),
        ("json", "big.json", Some("true")),
        ("log", "big.log", None),
        ("diff", "big.diff", Some("89abcde")),
        ("minjs", "big.min.js", Some("function")),
        ("minjson", "big.min.json", Some("true")),
    ]
}

fn block(kind: &str) -> String {
    match kind {
        "cpp" => corpus::cpp_corpus(4 * 1024 * 1024),
        "json" => (0..40_000)
            .map(|i| {
                format!("  {{\"id\": {i}, \"name\": \"item {i}\", \"ok\": true, \"tags\": [\"a\", \"b\"], \"v\": 1.5}},\n")
            })
            .collect(),
        "log" => (0..40_000)
            .map(|i| {
                format!("2026-11-13T10:00:{:02}.{i:06}Z INFO [worker-{}] request {i} handled in 12 ms path=/api/v1/items\n", i % 60, i % 8)
            })
            .collect(),
        "minjs" => (0..40_000)
            .map(|i| format!("function f{i}(a,b){{return a*2+b}}var s{i}=\"str {i}\";"))
            .collect(),
        "minjson" => (0..40_000)
            .map(|i| format!("{{\"id\":{i},\"name\":\"item {i}\",\"ok\":true,\"v\":1.5}},"))
            .collect(),
        // Hunks of code whose header opens a brace they never close, as git's function context does.
        "diff" => (0..10_000)
            .map(|i| {
                format!(
                    "diff --git a/src/module_{i}/handler.rs b/src/module_{i}/handler.rs\n\
                     index 1234567..89abcde 100644\n\
                     --- a/src/module_{i}/handler.rs\n\
                     +++ b/src/module_{i}/handler.rs\n\
                     @@ -{i},9 +{i},10 @@ impl Handler for Module{i} {{\n     \
                     fn handle(&mut self, request: &Request, context: &mut Context) -> Result<Response> {{\n         \
                     let options = context.options().with_timeout(self.timeout);\n-        \
                     let value = compute(request.body(), &options).unwrap_or_default();\n+        \
                     let value = compute(request.body(), &options)?;\n+        \
                     context.metrics().record(\"module_{i}\", value.len());\n         \
                     let response = Response::new(value).with_status(Status::Ok);\n         \
                     self.cache.insert(request.key(), response.clone());\n         \
                     Ok(response)\n     }}\n"
                )
            })
            .collect(),
        _ => unreachable!("a known kind"),
    }
}

fn generate(private: &Private, kind: &str, name: &str, bytes: usize) -> PathBuf {
    let path = private.project().join(name);
    let mut out = BufWriter::new(File::create(&path).expect("the file"));
    let block = block(kind);
    let (head, tail) = match kind {
        "json" => ("[\n", "  {\"id\": -1, \"ok\": true}\n]\n"),
        "minjs" => ("", "\n"),
        "minjson" => ("[", "{}]\n"),
        _ => ("", ""),
    };
    out.write_all(head.as_bytes()).expect("written");
    // At least one block: the first screen shows its start.
    let mut written = head.len();
    loop {
        out.write_all(block.as_bytes()).expect("written");
        written += block.len();
        if written + block.len() > bytes {
            break;
        }
    }
    out.write_all(tail.as_bytes()).expect("written");
    out.flush().expect("flushed");
    path
}

fn init(extra: &str) -> String {
    format!("{extra}\n{PROBE}")
}

fn visit(core: &mut CoreUi, path: &Path) -> (ned_base::InputSeq, Instant) {
    core.keys("C-x C-f C-a C-k");
    let seq = core.type_text(&path.display().to_string());
    let started = Instant::now();
    let mut last = core.wait(|_| true);
    while last.input_seq < seq {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the prompt took no name: {:?} at {:?} of {seq:?}",
            echo_text(&last),
            last.input_seq
        );
        let (shown, now) = (last.seq, Instant::now());
        last = core.wait(|s| s.seq > shown || now.elapsed() > Duration::from_millis(200));
    }
    let pressed = Instant::now();
    (core.keys("RET"), pressed)
}

const PROBE: &str = r#"
ned.command.define("bench-probe", { doc = "Say the buffer's load and tree.",
  run = function()
    local b = ned.buffer.current()
    local s = ned.syntax.state(b) or {}
    local report = ned.perf.report()
    local core, slowest, slowest_ms = report.core, "-", 0
    for _, name in ipairs({ "input_dispatch", "command", "lua_callback", "event_delivery", "service_apply",
        "redisplay", "highlight" }) do
      local span = report.spans[name]
      if span and span.max_ms > slowest_ms then slowest, slowest_ms = name, span.max_ms end
    end
    ned.message(string.format("probe len=%d ro=%s tree=%s worst=%.1f/%.1f/%.1f@%s:%.1f", b:len(),
      tostring(b.read_only), tostring(s.version), core.worst_batch_ms, core.worst_apply_ms, core.worst_poll_ms,
      slowest, slowest_ms))
  end })
ned.keymap.set("global", "<f3>", "bench-probe")
ned.command.define("bench-node", { doc = "Say the node at point.",
  run = function()
    local n = ned.syntax.tree_at(nil, ned.view.current():selections()[1].head)
    ned.message("node " .. (n and n.type or "none"))
  end })
ned.keymap.set("global", "<f4>", "bench-node")
"#;

fn coloured(s: &Snapshot, needle: &str) -> bool {
    let default = s.styles.default_style().fg;
    rows(s).into_iter().any(|(text, colours)| {
        text.match_indices(needle)
            .any(|(at, _)| colours.get(at).copied().flatten().is_some_and(|c| c != default))
    })
}

/// Resident and peak memory in MB, NaN if unavailable.
fn memory() -> (f64, f64) {
    let mb = |bytes: Option<u64>| bytes.map_or(f64::NAN, |bytes| bytes as f64 / 1e6);
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    // `/proc` counts in KiB, written `kB`.
    let peak = status
        .lines()
        .find_map(|l| l.strip_prefix("VmHWM:"))
        .and_then(|v| v.trim().strip_suffix("kB")?.trim_end().parse::<u64>().ok())
        .map(|kib| kib * 1024);
    (mb(ned_platform::mem::resident_bytes()), mb(peak))
}

fn key(core: &mut CoreUi, spec: &str) -> Duration {
    let started = Instant::now();
    let seq = core.keys(spec);
    core.wait(|s| s.input_seq >= seq);
    started.elapsed()
}

/// Buffer length, read-only flag, tree version or `nil`, latency and worst core timings (ms).
fn probe(core: &mut CoreUi) -> (usize, bool, String, Duration, String) {
    let started = Instant::now();
    let seq = core.keys("<f3>");
    let said = core.wait(|s| s.input_seq >= seq && echo_text(s).contains("probe len="));
    let took = started.elapsed();
    let echo = echo_text(&said);
    let field = |name: &str| {
        echo.split_whitespace()
            .find_map(|w| w.strip_prefix(name))
            .unwrap_or_default()
            .to_owned()
    };
    (
        field("len=").parse().unwrap_or(0),
        field("ro=") == "true",
        field("tree="),
        took,
        field("worst="),
    )
}

fn summary(samples: &[Duration]) -> String {
    if samples.is_empty() {
        return "-".to_owned();
    }
    let mut ms: Vec<f64> = samples.iter().map(|d| d.as_secs_f64() * 1e3).collect();
    ms.sort_by(f64::total_cmp);
    format!(
        "p50 {:.1} p99 {:.1} max {:.1} (n {})",
        ms[ms.len() / 2],
        ms[(ms.len() * 99).div_ceil(100) - 1],
        ms[ms.len() - 1],
        ms.len()
    )
}

/// The default leaves enough samples for a 99th percentile.
fn keys_after() -> usize {
    std::env::var("NED_BIG_KEYS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(200)
}

fn sizes(var: &str, default: &[usize]) -> Vec<usize> {
    std::env::var(var).map_or_else(
        |_| default.to_vec(),
        |v| v.split(',').filter_map(|s| s.trim().parse().ok()).collect(),
    )
}

#[test]
#[ignore = "a bench, run by hand: it writes files of up to 1 GB"]
fn bigfiles_open() {
    let only = std::env::var("NED_BIG_KINDS").ok();
    for mb in sizes("NED_BIG_MB", &[10, 100, 1000]) {
        for (kind, name, word) in kinds() {
            if only
                .as_deref()
                .is_some_and(|only| !only.split(',').any(|k| k == kind))
            {
                continue;
            }
            open_one(kind, name, word, mb);
        }
    }
}

fn open_one(kind: &str, name: &str, word: Option<&str>, mb: usize) {
    let private = Private::new(&format!("big-{kind}-{mb}")).expect("a private directory");
    private.with_area_keys().expect("Emacs settings");
    let path = generate(&private, kind, name, mb * MB);
    let bytes = std::fs::metadata(&path).expect("the file").len() as usize;
    private.init_lua(&init("")).expect("init.lua");
    let plan = StartupPlan {
        info: StartupInfo::default(),
        files: Vec::new(),
        notice: None,
    };
    let mut core = CoreUi::start(&private, plan, Box::new(|_| {}));
    // Warm up the grammar and queries before timing the large file.
    if let Some(word) = word {
        let warm = private
            .project()
            .join(format!("warm.{}", name.rsplit('.').next().unwrap_or("txt")));
        let unit: String = block(kind).chars().take(4096).collect();
        std::fs::write(&warm, unit).expect("the warm file");
        let (_, pressed) = visit(&mut core, &warm);
        let mut last = core.wait(|_| true);
        while !coloured(&last, word) && pressed.elapsed() < COLOUR_WAIT {
            let (seq, now) = (last.seq, Instant::now());
            last = core.wait(|s| s.seq > seq || now.elapsed() > Duration::from_millis(200));
        }
    }
    // Check the buffer name too. The warm file can have the same prefix.
    let head: String = block(kind).chars().take(12).collect();
    let (rss_before, _) = memory();
    let (seq, started) = visit(&mut core, &path);
    let shown = |s: &Snapshot| {
        s.input_seq >= seq
            && shown_buffer(s).as_deref() == Some(name)
            && rows(s).iter().any(|(row, _)| row.contains(&head))
    };
    let mut last = core.wait(|_| true);
    while !shown(&last) {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "{kind} {mb} MB: the first screen never showed: {:?} {:?}",
            rows(&last)
                .iter()
                .take(3)
                .map(|(r, _)| r.chars().take(60).collect::<String>())
                .collect::<Vec<_>>(),
            echo_text(&last)
        );
        let (seq, now) = (last.seq, Instant::now());
        last = core.wait(|s| s.seq > seq || now.elapsed() > Duration::from_millis(500));
    }
    let first_frame = started.elapsed();
    // The first colour can arrive after loading, so it has its own deadline.
    let mut first_colour = None;
    let mut during = Vec::new();
    let mut loaded = None;
    let mut refused = String::new();
    while loaded.is_none() || (first_colour.is_none() && word.is_some() && started.elapsed() < COLOUR_WAIT) {
        let last = core.wait(|_| true);
        if first_colour.is_none() && word.is_some_and(|word| coloured(&last, word)) {
            first_colour = Some(started.elapsed());
        }
        if loaded.is_none() {
            let (len, read_only, _, took, _) = probe(&mut core);
            during.push(took);
            if !read_only && len >= bytes.saturating_sub(16) {
                loaded = Some(started.elapsed());
            } else if refused.is_empty() {
                // The buffer should reject edits while the file is still streaming in.
                let seq = core.keys("x");
                refused = echo_text(&core.wait(|s| s.input_seq >= seq));
            }
        }
        assert!(started.elapsed() < Duration::from_secs(600), "the load ends");
        let (seq, now) = (last.seq, Instant::now());
        core.wait(|s| s.seq > seq || now.elapsed() > Duration::from_millis(20));
    }
    let (rss_loaded, _) = memory();
    let after: Vec<Duration> = (0..keys_after()).map(|_| key(&mut core, "x")).collect();
    let (rss, peak) = memory();
    let end_started = Instant::now();
    let seq = core.keys("M->");
    let mut jump = None;
    if let Some(word) = word {
        let deadline = Instant::now() + COLOUR_WAIT;
        let mut last = core.wait(|s| s.input_seq >= seq);
        while !coloured(&last, word) && Instant::now() < deadline {
            let (seq, now) = (last.seq, Instant::now());
            last = core.wait(|s| s.seq > seq || now.elapsed() > Duration::from_millis(500));
        }
        jump = coloured(&last, word).then(|| end_started.elapsed());
    }
    let ms = |d: Option<Duration>| {
        d.map_or_else(
            || "never".to_owned(),
            |d| format!("{:.0} ms", d.as_secs_f64() * 1e3),
        )
    };
    println!(
        "BIG {kind} {mb} MB: first frame {}, first tree colour {}, loaded {}, rss loaded +{:.0} MB, after keys {:.0} MB \
         (+{:.0}, peak {:.0}), keys during load {}, keys after {}, end coloured after {}; refused: {:?}",
        ms(Some(first_frame)),
        ms(first_colour),
        ms(loaded),
        rss_loaded - rss_before,
        rss,
        rss - rss_before,
        peak,
        summary(&during),
        summary(&after),
        ms(jump),
        refused.lines().last().unwrap_or_default(),
    );
    drop(core);
    let _ = std::fs::remove_file(&path);
}

#[test]
#[ignore = "a bench, run by hand: it builds whole-file trees of hundreds of MB"]
fn bigfiles_whole_tree() {
    let kind = std::env::var("NED_TREE_KIND").unwrap_or_else(|_| "cpp".to_owned());
    let cpp = kind == "cpp";
    for mb in sizes("NED_TREE_MB", &[50, 200]) {
        let private = Private::new(&format!("tree-{kind}-{mb}")).expect("a private directory");
        private.with_area_keys().expect("Emacs settings");
        let path = generate(&private, &kind, &format!("tree.{kind}"), mb * MB);
        let bytes = std::fs::metadata(&path).expect("the file").len() as usize;
        // Override `auto` for large C++ trees only.
        let allow = if cpp {
            format!("ned.option.set(\"syntax.whole_tree_max_bytes\", {})", bytes + MB)
        } else {
            String::new()
        };
        private.init_lua(&init(&allow)).expect("init.lua");
        let plan = StartupPlan {
            info: StartupInfo::default(),
            files: Vec::new(),
            notice: None,
        };
        let mut core = CoreUi::start(&private, plan, Box::new(|_| {}));
        let (rss_before, _) = memory();
        let (seq, started) = visit(&mut core, &path);
        core.wait(|s| s.input_seq >= seq);
        let mut loaded = None;
        let mut building = Vec::new();
        let mut worst_loaded = String::new();
        let tree = loop {
            let (len, read_only, tree, _, worst) = probe(&mut core);
            if loaded.is_none() && !read_only && len >= bytes.saturating_sub(16) {
                loaded = Some(started.elapsed());
                worst_loaded = worst;
            }
            if tree != "nil" && !tree.is_empty() {
                break started.elapsed();
            }
            if loaded.is_some() {
                building.push(key(&mut core, "x"));
            }
            assert!(started.elapsed() < Duration::from_secs(1800), "the tree lands");
            thread::sleep(Duration::from_millis(100));
        };
        let (rss, peak) = memory();
        let worst_built = probe(&mut core).4;
        let after: Vec<Duration> = (0..keys_after()).map(|_| key(&mut core, "x")).collect();
        let worst_after = probe(&mut core).4;
        let seq = core.keys("M-< C-n C-n C-n <f4>");
        let node = core.wait(|s| s.input_seq >= seq && echo_text(s).contains("node "));
        let (tab, line) = if cpp {
            let seq = core.keys("M-< C-s r e t u r n RET C-a SPC SPC");
            core.wait(|s| s.input_seq >= seq);
            let tab = key(&mut core, "TAB");
            let indented = core.wait(|_| true);
            let line = rows(&indented)
                .into_iter()
                .map(|(row, _)| row)
                .find(|row| row.contains("return"))
                .unwrap_or_default();
            (tab, line)
        } else {
            (Duration::ZERO, String::new())
        };
        println!(
            "TREE {kind} {mb} MB: loaded {:.0} ms, tree after {:.0} ms, rss {:.0} MB (+{:.0}, peak {:.0}), keys while it \
             builds {}, keys after {}; {}; TAB {:.1} ms: {:?}; the core's worst batch/call/poll in ms @ its slowest span: at the \
             load's end {worst_loaded}, the tree built {worst_built}, after the keys {worst_after}",
            loaded.unwrap_or_default().as_secs_f64() * 1e3,
            tree.as_secs_f64() * 1e3,
            rss,
            rss - rss_before,
            peak,
            summary(&building),
            summary(&after),
            echo_text(&node).lines().last().unwrap_or_default(),
            tab.as_secs_f64() * 1e3,
            line.trim_end(),
        );
        drop(core);
        let _ = std::fs::remove_file(&path);
    }
}
