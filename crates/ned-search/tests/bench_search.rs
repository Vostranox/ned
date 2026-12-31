// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The keystroke budget includes compilation and uses thread CPU time.
//! The continuation can run in parallel, so xtask leaves the `_all_cores` bench unpinned.
//! Only the rope engine has a highlight budget. Backtracking times are informational.
//! Dense logs expose parsing costs that grow with the number of messages in a window.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test stops at its first broken expectation"
)]

use std::hint::black_box;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::budget::bench_report;
use ned_base::{CancelToken, CpuBudget};
use ned_search::buffer::{Direction, FailMemo, Searcher, Step, StepLimit, highlight};
use ned_search::locus::{LocusParser, RuleSet};
use ned_search::regex::{CaseMode, Context, Engine, Pattern, Syntax};
use ned_text::Text;

const BUFFER_BYTES: usize = 100 << 20;

const LINE_BYTES: usize = 20 << 20;

const LOG_BYTES: usize = 8 << 20;

/// The batch size of the compile pipeline.
const BATCH: usize = 256 << 10;

/// `#` and `@` must stay absent for the failing searches.
fn buffer() -> Text {
    let words = [
        "defun", "buffer", "let", "point", "window", "insert", "value", "self", "return", "make", "string",
        "ñandú", "(car", "cdr)", "if", "else", "nil",
    ];
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut s = String::with_capacity(BUFFER_BYTES + 256);
    let mut line = 0u64;
    while s.len() < BUFFER_BYTES {
        line += 1;
        let width = 20 + (next() % 80) as usize;
        let start = s.len();
        if line.is_multiple_of(3_000) {
            s.push_str("  (make_string 3 ?x)");
        }
        while s.len() - start < width {
            s.push_str(words[(next() % words.len() as u64) as usize]);
            s.push(' ');
        }
        s.push('\n');
    }
    Text::from(s.as_str())
}

/// `valuex` must fail after a frequent prefix.
fn one_line() -> Text {
    let mut s = String::with_capacity(LINE_BYTES + 64);
    s.push('[');
    let mut n = 0u64;
    while s.len() < LINE_BYTES {
        s.push_str(&format!("{{\"key{n}\":\"value {n}\",\"n\":{n}}},"));
        n += 1;
    }
    s.push_str("{}]\n");
    Text::from(s.as_str())
}

fn thread_cpu() -> Duration {
    ned_platform::thread_cpu_time().expect("a per-thread CPU clock")
}

fn budget() -> CpuBudget {
    CpuBudget::new(std::thread::available_parallelism().map_or(4, |n| n.get()))
}

/// Returns the step's CPU time and wall time through the continuation.
fn keystroke(
    text: &Text,
    pattern: &dyn Fn() -> Pattern,
    from: usize,
    (dir, wrap): (Direction, bool),
    memo: &mut FailMemo,
    budget: &CpuBudget,
) -> (Duration, Duration) {
    let (start, cpu) = (Instant::now(), thread_cpu());
    let pattern = pattern();
    if memo.fails(text, &pattern, from, dir, wrap) {
        return (thread_cpu() - cpu, start.elapsed());
    }
    let searcher = Searcher::new(&pattern).unwrap();
    let limit = StepLimit::keystroke(start);
    let decided = match dir {
        Direction::Forward => searcher.find_next(text, from, wrap, limit),
        Direction::Backward => searcher.find_prev(text, from, wrap, limit),
    }
    .unwrap();
    let step = thread_cpu() - cpu;
    let found = match decided {
        Step::Found(hit) => Some(hit),
        Step::NotFound => None,
        Step::Continue(search) => search.run_in(budget, &CancelToken::never()).unwrap(),
    };
    if found.is_none() {
        memo.record(text, &pattern, from, dir, wrap);
    }
    (step, start.elapsed())
}

fn typing(
    text: &Text,
    typed: &str,
    from: usize,
    (dir, wrap): (Direction, bool),
    budget: &CpuBudget,
) -> (Duration, Duration) {
    let mut memo = FailMemo::default();
    let mut worst = (Duration::ZERO, Duration::ZERO);
    for end in typed.char_indices().map(|(i, c)| i + c.len_utf8()) {
        let prefix = &typed[..end];
        let (step, shown) = keystroke(
            text,
            &|| Pattern::isearch(prefix, true, CaseMode::Smart),
            from,
            (dir, wrap),
            &mut memo,
            budget,
        );
        worst = (worst.0.max(step), worst.1.max(shown));
    }
    eprintln!(
        "B12 typing {typed:?} {dir:?} wrap={wrap}: step {:?}, shown {:?}",
        worst.0, worst.1
    );
    worst
}

/// Skip the continuation. Backtracking over 100 MB can take seconds.
fn regexp_step(text: &Text, src: &str, syntax: Syntax, from: usize) -> Duration {
    let mut worst = Duration::ZERO;
    for dir in [Direction::Forward, Direction::Backward] {
        let (start, cpu) = (Instant::now(), thread_cpu());
        let pattern = Pattern::compile(src, syntax, CaseMode::Smart, Context::Buffer).unwrap();
        let searcher = Searcher::new(&pattern).unwrap();
        let limit = StepLimit::keystroke(start);
        let decided = match dir {
            Direction::Forward => searcher.find_next(text, from, true, limit),
            Direction::Backward => searcher.find_prev(text, from, true, limit),
        };
        let took = thread_cpu() - cpu;
        black_box(decided.unwrap());
        eprintln!("B12 regexp {src:?} {dir:?}: step {took:?}");
        worst = worst.max(took);
    }
    worst
}

fn highlight_time(text: &Text, pattern: &Pattern, visible: Range<usize>) -> Duration {
    let searcher = Searcher::new(pattern).unwrap();
    let mut times: Vec<Duration> = (0..101)
        .map(|_| {
            let start = Instant::now();
            black_box(highlight(&searcher, text, visible.clone()).unwrap());
            start.elapsed()
        })
        .collect();
    times.sort();
    let median = times[times.len() / 2];
    eprintln!("B12 highlight {:?}: {median:?}", pattern.source());
    median
}

fn typed_literals(text: &Text, line: &Text, budget: &CpuBudget) -> (Duration, Duration) {
    let middle = text.len() / 2;
    let mut worst_step = Duration::ZERO;
    let mut worst_shown = Duration::ZERO;
    for (typed, dir, wrap) in [
        ("make_string", Direction::Forward, false),
        ("make_string", Direction::Backward, false),
        ("#@!#", Direction::Forward, false),
        ("make_strinx", Direction::Forward, false),
        ("make_strinx", Direction::Forward, true),
        ("make_strinx", Direction::Backward, true),
    ] {
        let (step, shown) = typing(text, typed, middle, (dir, wrap), budget);
        worst_step = worst_step.max(step);
        worst_shown = worst_shown.max(shown);
    }
    for (dir, from) in [(Direction::Forward, 0), (Direction::Backward, line.len())] {
        let (step, shown) = typing(line, "valuex", from, (dir, true), budget);
        worst_step = worst_step.max(step);
        worst_shown = worst_shown.max(shown);
    }
    (worst_step, worst_shown)
}

#[test]
#[ignore = "bench: cargo xtask bench --report B12"]
fn b12_isearch_100mb() {
    let text = buffer();
    let line = one_line();
    let middle = text.len() / 2;
    let (mut worst_step, _) = typed_literals(&text, &line, &budget());
    for (src, syntax) in [
        (r"foo\s+bar", Syntax::Ned),
        (r"\([^)]*\)zz", Syntax::Ned),
        (r"\d\s+\d", Syntax::Ned),
        (r"(?<=\(defun )zzz", Syntax::Ned),
        (r"(?<![a-z])[a-z]{3}[0-9]{2}(?![a-z])", Syntax::Ned),
        (r"(\w+)\s+\1zz", Syntax::Ned),
        (r"\_<make_string\_>", Syntax::Emacs),
        (r"\<window\>", Syntax::Emacs),
        (r"foo\s-+bar", Syntax::Emacs),
    ] {
        worst_step = worst_step.max(regexp_step(&text, src, syntax, middle));
    }
    worst_step = worst_step.max(regexp_step(&line, r"value\s+x", Syntax::Ned, line.len() / 2));
    let rope = text.rope();
    let first = rope.byte_to_line(middle);
    let visible = rope.line_to_byte(first)..rope.line_to_byte(first + 60);
    let regexp = |src: &str, syntax| Pattern::compile(src, syntax, CaseMode::Smart, Context::Buffer).unwrap();
    let mut worst_highlight = Duration::ZERO;
    for (pattern, text, visible) in [
        (
            Pattern::isearch("make_string", true, CaseMode::Smart),
            &text,
            visible.clone(),
        ),
        (regexp(r"foo\s+bar", Syntax::Ned), &text, visible.clone()),
        (regexp(r"\d\s+\d", Syntax::Ned), &text, visible.clone()),
        (regexp(r"foo\s-+bar", Syntax::Emacs), &text, visible.clone()),
        (Pattern::isearch("valuex", true, CaseMode::Smart), &line, 0..4000),
        (regexp(r"(?<=\(defun )zzz", Syntax::Ned), &text, visible.clone()),
        (regexp(r"(\w+)\s+\1zz", Syntax::Ned), &text, visible.clone()),
    ] {
        let median = highlight_time(text, &pattern, visible);
        if pattern.engine() == Engine::Rust {
            worst_highlight = worst_highlight.max(median);
        }
    }
    bench_report(
        "B12",
        "isearch_core_per_key",
        worst_step.as_secs_f64() * 1e3,
        "ms",
    );
    bench_report(
        "B12",
        "isearch_highlight",
        worst_highlight.as_secs_f64() * 1e6,
        "us",
    );
}

#[test]
#[ignore = "bench: cargo xtask bench --report B12"]
fn b12_isearch_shown_all_cores() {
    let (_, worst_shown) = typed_literals(&buffer(), &one_line(), &budget());
    bench_report(
        "B12",
        "isearch_match_shown",
        worst_shown.as_secs_f64() * 1e3,
        "ms",
    );
}

fn build_log() -> String {
    let corpus = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/data/oracles/locus/corpus");
    let mut diagnostics = String::new();
    let mut names: Vec<PathBuf> = std::fs::read_dir(&corpus)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    names.sort();
    for path in names.iter().filter(|p| !p.ends_with("grep.txt")) {
        diagnostics.push_str(&std::fs::read_to_string(path).unwrap());
    }
    let mut log = String::with_capacity(LOG_BYTES + diagnostics.len() + 4096);
    let mut n = 0;
    while log.len() < LOG_BYTES {
        for _ in 0..2_000 {
            log.push_str(&format!(
                "[{n}/99999] Building CXX object src/CMakeFiles/engine.dir/module_{}/file_{n}.cpp.o\n",
                n % 97
            ));
            n += 1;
        }
        log.push_str(&diagnostics);
    }
    log
}

fn dense_rustc() -> String {
    (0..20_000)
        .map(|i| {
            format!(
                "error[E0308]: mismatched types\n --> src/m{}.rs:{}:9\n{} |     let x = {i};\n",
                i % 50,
                i + 1,
                i + 1
            )
        })
        .collect()
}

fn gcov() -> String {
    let mut s = String::new();
    let mut n = 0;
    while s.len() < (2 << 20) {
        if n % 1_000 == 0 {
            s.push_str(&format!("        -:    0:Source:src/f{n}.c\n"));
        }
        n += 1;
        match n % 3 {
            0 => s.push_str(&format!("        {n}:{n:5}:    call();\n")),
            1 => s.push_str(&format!("    #####:{n:5}:    never();\n")),
            _ => s.push_str(&format!("        -:{n:5}:}}\n")),
        }
    }
    s
}

fn rate(rules: &Arc<RuleSet>, name: &str, log: &str, size: Option<usize>) -> f64 {
    let mut rates: Vec<f64> = (0..5)
        .map(|_| {
            let start = Instant::now();
            let messages = match size {
                Some(size) => parse_chunked(Arc::clone(rules), log, size),
                None => LocusParser::parse(Arc::clone(rules), log).loci.len(),
            };
            let took = start.elapsed().as_secs_f64();
            assert!(messages > 1_000, "{name}");
            log.len() as f64 / 1e6 / took
        })
        .collect();
    rates.sort_by(f64::total_cmp);
    let median = rates[rates.len() / 2];
    eprintln!("B21 {name} in {size:?}: {median:.1} MB/s");
    median
}

#[test]
#[ignore = "bench: cargo xtask bench --report B21"]
fn b21_compile_parse() {
    let rules = RuleSet::builtin();
    let (log, rustc, gcov) = (build_log(), dense_rustc(), gcov());
    let build_log = rate(&rules, "build log", &log, Some(64 << 10));
    let dense = [
        rate(&rules, "rustc", &rustc, Some(BATCH)),
        rate(&rules, "rustc", &rustc, None),
        rate(&rules, "gcov", &gcov, Some(BATCH)),
        rate(&rules, "gcov", &gcov, None),
    ]
    .into_iter()
    .fold(f64::INFINITY, f64::min);
    bench_report("B21", "compile_parse", build_log, "MB/s");
    bench_report("B21", "compile_parse_dense", dense, "MB/s");
}

fn parse_chunked(rules: Arc<RuleSet>, log: &str, size: usize) -> usize {
    let mut parser = LocusParser::new(rules);
    let mut messages = 0;
    let mut rest = log;
    while !rest.is_empty() {
        let mut cut = size.min(rest.len());
        while !rest.is_char_boundary(cut) {
            cut += 1;
        }
        messages += parser.feed(&rest[..cut]).loci.len();
        rest = &rest[cut..];
    }
    messages + parser.finish().loci.len()
}
