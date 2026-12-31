// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! For multi-cursor searches, B9 measures core time per key and B12 measures
//! time until all cursor results are ready.

#![allow(clippy::unwrap_used, reason = "a bench stops at its first broken expectation")]

use std::fmt::Write as _;
use std::future::Future;
use std::hint::black_box;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use ned_base::Prio;
use ned_base::budget::bench_report;
use ned_base::{BufferId, CancelToken, CpuPool, PoolConfig, Version};
use ned_edit::isearch::{Case, CursorsPass, Outcome, Query, match_at, step};
use ned_layout::{Doc, LayoutParams, ScrollPolicy, ViewLayout, WrapMode};
use ned_search::buffer::{FailMemo, Searcher, StepLimit, highlight};
use ned_search::regex::Syntax;
use ned_text::Text;

const BUFFER_BYTES: usize = 100 << 20;

const VISIBLE_LINES: usize = 60;

const RUNS: usize = 5;

const LIST_BYTES: usize = 256 << 10;

/// Match `CORE_PIECE` and `ON_CORE_TIME` in `pickers::lines`.
const LIST_PIECE: usize = 1 << 10;
const LIST_CORE_TIME: Duration = Duration::from_micros(250);

const CURSORS_BYTES: usize = 50 << 20;
const CURSORS: usize = 1_000;

/// `make_string` occurs every 3,000 lines. `#` and `@` must never match.
fn buffer() -> Text {
    code(BUFFER_BYTES)
}

fn code(bytes: usize) -> Text {
    let words = [
        "defun", "buffer", "let", "point", "window", "insert", "value", "self", "return", "make", "string",
        "ñandú", "(car", "cdr)", "if", "else", "nil",
    ];
    let mut seed = 0x2545_f491_4f6c_dd1d_u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut s = String::with_capacity(bytes + 256);
    let mut line = 0_u64;
    while s.len() < bytes {
        line += 1;
        let width = 20 + usize::try_from(next() % 80).unwrap();
        let start = s.len();
        if line.is_multiple_of(3_000) {
            s.push_str("  (make_string 3 ?x)");
        }
        while s.len() - start < width {
            s.push_str(words[usize::try_from(next() % words.len() as u64).unwrap()]);
            s.push(' ');
        }
        s.push('\n');
    }
    Text::from(s.as_str())
}

#[expect(
    clippy::disallowed_methods,
    reason = "the test thread, no core, waits for the CPU pool"
)]
fn block_on<F: Future>(f: F) -> F::Output {
    struct Unpark(Thread);
    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut f = pin!(f);
    loop {
        if let Poll::Ready(out) = f.as_mut().poll(&mut cx) {
            return out;
        }
        thread::park();
    }
}

fn median(mut times: Vec<Duration>) -> Duration {
    times.sort();
    times[times.len() / 2]
}

fn p99(mut times: Vec<Duration>) -> Duration {
    times.sort();
    times[(times.len() * 99).div_ceil(100) - 1]
}

/// Core time includes compilation. Time to a match also includes the pool continuation.
fn key(
    text: &Text,
    query: &Query,
    from: usize,
    forward: bool,
    grown: Option<&std::ops::Range<usize>>,
    memo: &mut FailMemo,
    pool: &CpuPool,
) -> (Duration, Duration, Option<std::ops::Range<usize>>) {
    let start = Instant::now();
    let searcher = query.searcher().unwrap();
    if let Some(last) = grown.filter(|_| !forward)
        && let Some(m) = match_at(&searcher, text, last.start)
            .unwrap()
            .filter(|m| m.end <= from)
    {
        let core = start.elapsed();
        return (core, core, Some(m));
    }
    let origin = match grown.filter(|_| !forward) {
        Some(last) => (last.end + 1).min(from),
        None => from,
    };
    let outcome = step(&searcher, memo, text, origin, forward, start).unwrap();
    let core = start.elapsed();
    let found = match outcome {
        Outcome::Found(m) => Some(m.range),
        Outcome::NotFound => None,
        Outcome::Pending(rest) => block_on(rest.continue_on(pool, CancelToken::never()))
            .unwrap()
            .map(|hit| hit.range),
    };
    let shown = start.elapsed();
    if found.is_none() {
        let direction = if forward {
            ned_search::buffer::Direction::Forward
        } else {
            ned_search::buffer::Direction::Backward
        };
        memo.record(text, searcher.pattern(), origin, direction, false);
    }
    (core, shown, black_box(found))
}

fn query(text: &str, regexp: bool) -> Query {
    query_in(text, regexp, Syntax::Ned)
}

fn query_in(text: &str, regexp: bool, syntax: Syntax) -> Query {
    Query {
        text: text.to_owned(),
        regexp,
        case: Case::Smart,
        lax: true,
        syntax,
    }
}

/// The largest per-key medians for core time and time to a result can come from different keys.
fn typing(
    text: &Text,
    (typed, syntax): (&str, Syntax),
    regexp: bool,
    from: usize,
    forward: bool,
    pool: &CpuPool,
) -> (Duration, Duration) {
    let keys: Vec<Query> = if regexp {
        vec![query_in(typed, true, syntax)]
    } else {
        typed
            .char_indices()
            .map(|(i, c)| query(&typed[..i + c.len_utf8()], false))
            .collect()
    };
    let mut times: Vec<(Vec<Duration>, Vec<Duration>)> = vec![(Vec::new(), Vec::new()); keys.len()];
    for _ in 0..RUNS {
        let mut memo = FailMemo::default();
        let mut last = None;
        for (q, (cores, shown)) in keys.iter().zip(&mut times) {
            let (core, until, found) = key(text, q, from, forward, last.as_ref(), &mut memo, pool);
            cores.push(core);
            shown.push(until);
            last = found.or(last);
        }
    }
    let worst = times
        .into_iter()
        .fold((Duration::ZERO, Duration::ZERO), |worst, (cores, shown)| {
            (worst.0.max(median(cores)), worst.1.max(median(shown)))
        });
    eprintln!(
        "B12 isearch {typed:?} ({syntax:?}) forward={forward}: core {:?}, shown {:?}",
        worst.0, worst.1
    );
    worst
}

fn highlight_time(text: &Text, typed: &str) -> Duration {
    highlight_query(text, &query(typed, false))
}

fn highlight_query(text: &Text, q: &Query) -> Duration {
    let searcher = q.searcher().unwrap();
    let rope = text.rope();
    let first = rope.byte_to_line(text.len() / 2);
    let visible = rope.line_to_byte(first)..rope.line_to_byte(first + VISIBLE_LINES);
    let times = (0..101)
        .map(|_| {
            let start = Instant::now();
            black_box(highlight(&searcher, text, visible.clone()).unwrap());
            start.elapsed()
        })
        .collect();
    median(times)
}

#[test]
#[ignore = "bench: cargo xtask bench --report B12"]
fn b12_isearch_keys() {
    let text = buffer();
    // Measure highlights first because pool work can temporarily lower CPU clock speeds.
    let lit = highlight_time(&text, "make_string");
    let lax = highlight_time(&text, "let value");
    let python = highlight_query(&text, &query_in("(make|defun)", true, Syntax::Python));
    let pool = CpuPool::new(PoolConfig::for_machine());
    let middle = text.len() / 2;
    let mut core = Duration::ZERO;
    for (typed, regexp, from, forward) in [
        (("make_string", Syntax::Ned), false, middle, true),
        (("make_string", Syntax::Ned), false, middle, false),
        (("#@!#", Syntax::Ned), false, middle, true),
        (("make_strinx", Syntax::Ned), false, middle, true),
        (("make_strinx", Syntax::Ned), false, 0, true),
        ((r"value\s+x", Syntax::Ned), true, middle, true),
        ((r"value\s+x", Syntax::Python), true, middle, true),
        (("(make|defun)", Syntax::Python), true, middle, true),
    ] {
        core = core.max(typing(&text, typed, regexp, from, forward, &pool).0);
    }
    eprintln!("B12 isearch highlight: literal {lit:?}, lax {lax:?}, python {python:?}");
    bench_report("B12", "isearch_core_per_key", core.as_secs_f64() * 1e3, "ms");
    bench_report(
        "B12",
        "isearch_highlight",
        lit.max(lax).max(python).as_secs_f64() * 1e6,
        "us",
    );
}

/// The `_all_cores` suffix lets xtask run the benchmark on all cores.
#[test]
#[ignore = "bench: cargo xtask bench --report B12"]
fn b12_isearch_shown_all_cores() {
    let text = buffer();
    let pool = CpuPool::new(PoolConfig::for_machine());
    let middle = text.len() / 2;
    let mut shown = Duration::ZERO;
    for (typed, forward) in [
        ("make_string", true),
        ("make_string", false),
        ("make_strinx", true),
    ] {
        shown = shown.max(typing(&text, (typed, Syntax::Ned), false, middle, forward, &pool).1);
    }
    bench_report("B12", "isearch_match_shown", shown.as_secs_f64() * 1e3, "ms");
}

#[test]
#[ignore = "bench: cargo xtask bench --report B12"]
fn b12_isearch_highlight_long_line() {
    let mut line = String::from("[");
    for n in 0.. {
        if line.len() >= 4 << 20 {
            break;
        }
        let _ = write!(
            line,
            "{{\"id\":{n},\"name\":\"make_string {n}\",\"tags\":[\"let\",\"value\"]}},"
        );
    }
    line.push_str("{}]\n");
    let text = Text::from(line.as_str());
    let doc = Doc::new(BufferId::default(), &text, Version(1));
    let mut view = ViewLayout::new(LayoutParams {
        text_cols: 100,
        wrap: WrapMode::Char,
        ..LayoutParams::default()
    });
    view.set_rows(u32::try_from(VISIBLE_LINES).unwrap());
    let middle = text.len() / 2;
    view.ensure_visible(&doc, middle, ScrollPolicy::Recenter, 0);
    let walks = (0..101)
        .map(|_| {
            let start = Instant::now();
            black_box(view.shown_bytes(&doc));
            start.elapsed()
        })
        .collect();
    let shown = view.shown_bytes(&doc);
    let searcher = query("make_string", false).searcher().unwrap();
    let mut found = 0;
    let times = (0..101)
        .map(|_| {
            let start = Instant::now();
            found = 0;
            for part in &shown {
                found += black_box(highlight(&searcher, &text, part.clone()).unwrap()).len();
            }
            start.elapsed()
        })
        .collect();
    let took = median(times);
    let bytes: usize = shown.iter().map(|part| part.len()).sum();
    assert!(found > 0, "the shown rows hold matches");
    eprintln!(
        "B12 isearch highlight on a 4 MiB line: {took:?} for {bytes} bytes shown ({found} matches), \
         found from the layout in {:?}",
        median(walks)
    );
    bench_report(
        "B12",
        "isearch_highlight_long_line",
        took.as_secs_f64() * 1e6,
        "us",
    );
}

/// Mirror the private `pickers::lines` reader up to the point it hands work to the pool.
fn list_read(searcher: &Searcher, text: &Text) -> (Duration, usize) {
    let start = Instant::now();
    let deadline = start + LIST_CORE_TIME;
    let mut lines = Vec::new();
    let mut from = 0;
    while from < text.len() {
        let cut = from + LIST_PIECE;
        let to = if cut < text.len() {
            text.line_range(text.line_of(cut) + 1).start.min(text.len())
        } else {
            text.len()
        };
        searcher
            .for_each_bounded(text, from..to, &CancelToken::never(), |m| {
                let line = text.line_of(m.start);
                if lines.last() != Some(&line) {
                    lines.push(line);
                }
            })
            .unwrap();
        from = to;
        if Instant::now() >= deadline {
            break;
        }
    }
    (start.elapsed(), black_box(lines).len())
}

#[test]
#[ignore = "bench: cargo xtask bench --report B12"]
fn b12_isearch_list_read() {
    let text = code(LIST_BYTES);
    let mut worst = Duration::ZERO;
    for (typed, regexp) in [("e", false), ("value", false), (r"\w+", true), (".", true)] {
        let searcher = query(typed, regexp).searcher().unwrap();
        let mut lines = 0;
        let times = (0..101)
            .map(|_| {
                let (took, read) = list_read(&searcher, &text);
                lines = read;
                took
            })
            .collect();
        let took = p99(times);
        eprintln!("B12 isearch list read {typed:?}: {took:?} p99 on the core, {lines} lines");
        assert!(lines > 0, "the list reads lines on the core");
        worst = worst.max(took);
    }
    bench_report("B12", "isearch_core_per_key", worst.as_secs_f64() * 1e3, "ms");
}

fn cursor_times() -> (Duration, Duration) {
    let text = code(CURSORS_BYTES);
    let origins: Vec<usize> = (0..CURSORS)
        .map(|i| text.line_range(text.line_of(i * text.len() / CURSORS)).start)
        .collect();
    let pool = CpuPool::new(PoolConfig::for_machine());
    let (mut core, mut decided) = (Duration::ZERO, Duration::ZERO);
    for (typed, finds) in [("make_string", true), ("make_strinx", false)] {
        let (mut cores, mut ends) = (Vec::new(), Vec::new());
        let mut found = 0;
        for _ in 0..21 {
            let start = Instant::now();
            let searcher = query(typed, false).searcher().unwrap();
            let mut pass = CursorsPass::new(searcher, text.clone(), true, &origins);
            pass.on_core(start + StepLimit::KEYSTROKE.time);
            cores.push(start.elapsed());
            let budget = pool.budget();
            found = block_on(pool.run(Prio::Interactive, CancelToken::never(), move |tok| {
                pass.on_pool(&budget, tok)
            }))
            .unwrap();
            ends.push(start.elapsed());
        }
        let (on_core, all) = (p99(cores), median(ends));
        eprintln!(
            "B9 isearch from {CURSORS} cursors {typed:?}: {on_core:?} p99 on the core, every cursor \
             decided in {all:?}, {found} found"
        );
        assert_eq!(found > 0, finds, "the cursors' matches of {typed:?}");
        core = core.max(on_core);
        decided = decided.max(all);
    }
    (core, decided)
}

#[test]
#[ignore = "bench: cargo xtask bench --report B9"]
fn b9_isearch_cursors() {
    let (core, _) = cursor_times();
    bench_report("B9", "cursors_1000_per_key", core.as_secs_f64() * 1e3, "ms");
}

#[test]
#[ignore = "bench: cargo xtask bench --report B12"]
fn b12_isearch_cursors_all_cores() {
    let (_, decided) = cursor_times();
    bench_report("B12", "isearch_match_shown", decided.as_secs_f64() * 1e3, "ms");
}
