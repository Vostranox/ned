// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Compare below the headers. The Emacs recordings in `tests/data/compile-ui/` have
//! four header lines and ned has one.

#![allow(
    clippy::expect_used,
    clippy::disallowed_methods,
    reason = "a test stops at its first broken expectation and reads its oracle files"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use ned_app::headless::{Harness, HarnessOpts, ext};
use ned_compile::buffer::{self, COMPILATION_MODE};
use ned_compile::request::CompileRequest;
use ned_compile::run;
use ned_core::redisplay::modeline::ModeLineProcess;
use ned_platform::time::{Zone, current_time_string};
use ned_proc::ExitStatus;
use regex::Regex;
use serde_json::Value;

/// The zone the oracle was recorded in.
const ZONE: &str = "CET-1CEST,M3.5.0,M10.5.0/3";

/// The host's core limit determines whether a real run gets this suffix.
const CORE_DUMPED: &str = " (core dumped)";

fn oracle_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/data/compile-ui")
}

struct Case {
    name: String,
    command: String,
    start: f64,
    duration: f64,
    status: ExitStatus,
    /// Only the recorded footer indicates a core dump.
    core_dumped: bool,
    text: String,
    mode_line: String,
}

fn cases() -> Vec<Case> {
    let dir = oracle_dir();
    let listed: Value =
        serde_json::from_str(&fs::read_to_string(dir.join("cases.json")).expect("cases.json"))
            .expect("cases.json is JSON");
    let read = |name: &str, ext: &str| {
        fs::read_to_string(dir.join("emacs").join(format!("{name}.{ext}"))).expect("a recorded case")
    };
    listed
        .as_array()
        .expect("a list")
        .iter()
        .map(|case| {
            let name = case["name"].as_str().expect("a name").to_owned();
            let status = &case["status"];
            let status = match (status["code"].as_i64(), status["signal"].as_i64()) {
                (Some(code), _) => ExitStatus::Code(i32::try_from(code).expect("a code")),
                (_, Some(signal)) => ExitStatus::Signal(i32::try_from(signal).expect("a signal")),
                _ => panic!("a status"),
            };
            let text = read(&name, "txt");
            Case {
                core_dumped: split_footer(&text).1.contains(&format!("{CORE_DUMPED} at ")),
                text,
                mode_line: read(&name, "mode-line"),
                command: case["command"].as_str().expect("a command").to_owned(),
                start: case["start"].as_f64().expect("a start"),
                duration: case["duration"].as_f64().expect("a duration"),
                status,
                name,
            }
        })
        .collect()
}

fn split_header(text: &str) -> (&str, &str) {
    let mut at = 0;
    for _ in 0..4 {
        at += text[at..].find('\n').expect("a header line") + 1;
    }
    text.split_at(at)
}

fn output(text: &str) -> &str {
    let (_, rest) = split_header(text);
    let footer = rest.rfind("\nCompilation ").expect("a footer");
    &rest[..footer]
}

#[test]
fn footers_are_emacs_bytes() {
    let zone = Zone::posix(ZONE).expect("the oracle's zone");
    for case in cases() {
        let end = case.start + case.duration;
        let ended = current_time_string(&zone, UNIX_EPOCH + Duration::from_secs_f64(end));
        let message = run::exit_message(case.status, case.core_dumped);
        let footer = buffer::footer(
            COMPILATION_MODE,
            &message,
            &ended,
            Duration::from_secs_f64(end - case.start),
        );
        let ours = format!("{}\n{footer}\n", output(&case.text));
        assert_eq!(ours, split_header(&case.text).1, "case {}", case.name);
    }
}

/// Keep command output literal, even when it looks like a footer.
fn split_footer(text: &str) -> (&str, &str) {
    let last = text.strip_suffix('\n').unwrap_or(text);
    text.split_at(last.rfind('\n').map_or(0, |i| i + 1))
}

fn masked(text: &str) -> String {
    let date =
        Regex::new(r"[A-Z][a-z]{2} [A-Z][a-z]{2} [ 0-9][0-9] [0-9]{2}:[0-9]{2}:[0-9]{2}").expect("a regex");
    let duration = Regex::new(r"duration [0-9:.]+( s)?").expect("a regex");
    let (body, footer) = split_footer(text);
    let footer = date.replace_all(footer, "DATE");
    let footer = duration
        .replace_all(&footer, "duration D")
        .replace(CORE_DUMPED, "");
    format!("{body}{footer}")
}

#[test]
fn real_runs_write_what_emacs_writes() {
    let mut h = Harness::new(HarnessOpts {
        services: ext::services("compile"),
        ..HarnessOpts::default()
    })
    .expect("a harness");
    for (name, value) in ned_platform::test_tools::posix_shell_vars() {
        h.core().services().env.set_user_var(name, Some(value));
    }
    let root = h.fixture().dir().to_path_buf();
    fs::create_dir_all(root.join("sub")).expect("a sub-directory");
    for case in cases() {
        // On Windows, MSYS sh reports an exit code for self-signals (512 for SIGINT).
        if ned_platform::RUNNING_ON_WINDOWS && matches!(case.status, ExitStatus::Signal(_)) {
            eprintln!(
                "skipped: case {}: a death by a signal, which Windows has not",
                case.name
            );
            continue;
        }
        let request = CompileRequest::new(&case.command, root.clone(), "compile");
        let b = h.update(|cx| run::start_now(cx, request)).expect("a run");
        h.wait_for(
            |h| {
                h.buffer("compile")
                    .lines()
                    .any(|l| l.starts_with("Compilation ") && l.contains(", duration "))
            },
            Duration::from_secs(20),
        )
        .expect("the run ends");
        let text = h.buffer("compile");
        let (header, ours) = text.split_once("\n\n").unwrap_or_default();
        assert!(
            header.starts_with(&format!("'{}' in ", case.command)),
            "case {}: {header}",
            case.name
        );
        let emacs = split_header(&case.text).1;
        assert_eq!(masked(ours), masked(emacs), "case {}", case.name);
        let mode_line = h.update(|cx| {
            cx.editor()
                .buffers
                .get(b)
                .and_then(|b| b.ext.get::<ModeLineProcess>())
                .map(|p| p.spans.iter().map(|s| s.text.as_str()).collect::<String>())
                .unwrap_or_default()
        });
        assert_eq!(mode_line, case.mode_line, "case {}", case.name);
    }
}
