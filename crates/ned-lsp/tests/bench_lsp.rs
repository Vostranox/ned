// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a bench stops at its first broken expectation")]

use std::hint::black_box;
use std::time::{Duration, Instant};

use ned_base::budget::bench_report;
use ned_lsp::lsp_types::CompletionResponse;
use ned_lsp::requests::Shaped;
use ned_lsp::{DocSync, PositionEncoding, SyncBatch, SyncKind};
use ned_rpc::message;
use ned_text::{ChangeSet, Text};
use serde_json::json;
use tokio_util::bytes::Bytes;

#[path = "../../ned-rpc/tests/fixtures/completion.rs"]
mod completion;

const RUNS: usize = 25;

/// Exclude setup and destruction of the returned value from the timing.
fn median<S, R>(mut setup: impl FnMut() -> S, mut f: impl FnMut(S) -> R) -> Duration {
    let mut times: Vec<Duration> = (0..RUNS)
        .map(|_| {
            let input = setup();
            let start = Instant::now();
            let output = f(black_box(input));
            let took = start.elapsed();
            drop(output);
            took
        })
        .collect();
    times.sort();
    times[RUNS / 2]
}

fn text(lines: usize) -> Text {
    let line = "    let übersicht = compute(&mut state, 中文, 😀);\n";
    Text::from(line.repeat(lines).as_str())
}

fn cursors(text: &Text, cursors: usize, spread: bool) -> ChangeSet {
    let lines = text.line_count() as usize;
    let step = if spread { lines / cursors } else { 1 };
    let first = if spread { 0 } else { lines / 2 };
    let mut builder = ChangeSet::builder(text.len());
    for i in 0..cursors {
        let line = u32::try_from(first + i * step).expect("few lines");
        builder.insert(text.line_range(line).start + 4, "x");
    }
    builder.build()
}

fn record_and_take(text: &Text, changes: &ChangeSet, encoding: PositionEncoding) -> Duration {
    let mut after = text.clone();
    changes.apply(&mut after);
    median(
        || DocSync::new(SyncKind::Incremental),
        |mut sync| {
            sync.record(text, changes, encoding);
            let batch = sync.take(&after).expect("a batch");
            assert!(
                matches!(&batch, SyncBatch::Incremental { ranges, .. } if ranges.len() == changes.edits().len())
            );
            black_box(batch);
        },
    )
}

fn separate_commits(text: &Text, encoding: PositionEncoding) -> Duration {
    let commits = || {
        let first = text.line_count() / 2;
        let mut now = text.clone();
        let mut commits = Vec::with_capacity(1_000);
        for line in first..first + 1_000 {
            let mut builder = ChangeSet::builder(now.len());
            builder.insert(now.line_range(line).start + 4, "x");
            let changes = builder.build();
            let before = now.clone();
            changes.apply(&mut now);
            commits.push((before, changes));
        }
        (commits, now)
    };
    median(commits, |(commits, now)| {
        let mut sync = DocSync::new(SyncKind::Incremental);
        for (before, changes) in &commits {
            sync.record(before, changes, encoding);
        }
        let batch = sync.take(&now).expect("a batch");
        assert!(matches!(&batch, SyncBatch::Incremental { ranges, .. } if ranges.len() == 1_000));
        (commits, batch)
    })
}

fn take(text: &Text, typed: usize, encoding: PositionEncoding) -> Duration {
    let record = || {
        let mut now = text.clone();
        let mut sync = DocSync::new(SyncKind::Incremental);
        let at = now.len() - 100;
        for i in 0..typed {
            let mut builder = ChangeSet::builder(now.len());
            builder.insert(at + i, "x");
            let changes = builder.build();
            let before = now.clone();
            changes.apply(&mut now);
            sync.record(&before, &changes, encoding);
        }
        assert_eq!(
            now.len(),
            text.len() + typed,
            "each sample starts with the original text"
        );
        (sync, now)
    };
    median(record, |(mut sync, now)| {
        black_box(sync.take(&now).expect("a batch"));
    })
}

fn size_mb(text: &Text) -> String {
    format!("{:.1} MB", text.len() as f64 / 1e6)
}

fn us(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e6
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e3
}

/// Exceed the incremental batch limit to measure the whole-text fallback.
fn take_bulk(text: &Text, edits: usize, encoding: PositionEncoding) -> Duration {
    let changes = cursors(text, edits, true);
    let mut after = text.clone();
    changes.apply(&mut after);
    median(
        || {
            let mut sync = DocSync::new(SyncKind::Incremental);
            sync.record(text, &changes, encoding);
            sync
        },
        |mut sync| {
            let batch = sync.take(&after).expect("a batch");
            assert!(batch.is_full());
            black_box(batch);
        },
    )
}

#[test]
#[ignore = "bench: cargo xtask bench --report B33"]
fn b33_docsync_take() {
    let mut slowest = Duration::ZERO;
    for lines in [25_000, 1_600_000] {
        let text = text(lines);
        for encoding in PositionEncoding::OFFERED {
            for typed in [1, 10] {
                let took = take(&text, typed, encoding);
                println!(
                    "take: {}, {encoding:?}, {typed} typed: {:.2} µs",
                    size_mb(&text),
                    us(took)
                );
                slowest = slowest.max(took);
            }
        }
        if lines == 1_600_000 {
            for encoding in PositionEncoding::OFFERED {
                let took = take_bulk(&text, 50_000, encoding);
                println!("take: 50 000 edits, {encoding:?}: {:.2} µs", us(took));
                slowest = slowest.max(took);
            }
        }
    }
    bench_report("B33", "docsync_take", us(slowest), "us");
}

#[test]
#[ignore = "bench: cargo xtask bench --report B26"]
fn b26_docsync_1000_cursors() {
    let text = text(250_000);
    let mut slowest = Duration::ZERO;
    for spread in [false, true] {
        let changes = cursors(&text, 1_000, spread);
        for encoding in PositionEncoding::OFFERED {
            let took = record_and_take(&text, &changes, encoding);
            println!("1 000 cursors, spread {spread}, {encoding:?}: {:.3} ms", ms(took));
            slowest = slowest.max(took);
        }
    }
    for encoding in PositionEncoding::OFFERED {
        let took = separate_commits(&text, encoding);
        println!("1 000 commits, {encoding:?}: {:.3} ms", ms(took));
        slowest = slowest.max(took);
    }
    bench_report("B26", "docsync_1000_cursors", ms(slowest), "ms");
}

/// Use the same reply as `ned-rpc`'s `decode_5000_items` to isolate decode regressions.
#[test]
#[ignore = "bench: cargo xtask bench --report B26"]
fn b26_decode_5000_items() {
    let list = json!({"isIncomplete": false, "items": (0..5_000).map(completion::item).collect::<Vec<_>>()});
    let reply = json!({"jsonrpc": "2.0", "id": 7, "result": list});
    let frame = Bytes::from(serde_json::to_vec(&reply).expect("JSON"));
    let took = median(
        || frame.clone(),
        |frame| {
            let Shaped(completion) =
                message::decode_reply::<Shaped<Option<CompletionResponse>>>(&frame).expect("a completion");
            let items = match completion {
                Some(CompletionResponse::List(list)) => list.items.len(),
                _ => 0,
            };
            assert_eq!(items, 5_000);
        },
    );
    bench_report("B26", "request_decode_5000_items", ms(took), "ms");
}

#[test]
#[ignore = "bench: cargo xtask bench --report B26"]
fn b26_semantic_tokens_decode() {
    let text = Text::from("let x = compute(y);\n".repeat(10_000).as_str());
    let mut data = [1, 4, 1, 0, 0, 0, 4, 7, 1, 0, 0, 8, 1, 0, 0].repeat(10_000);
    data[0] = 0;
    let raw = ned_lsp::RawJson::encode(&json!({"data": data})).expect("encode tokens");
    let took = median(
        || (),
        |()| {
            let tokens = ned_lsp::semantic::Tokens::decode(&raw, None).expect("valid response");
            let placed: Vec<_> = tokens.ranges(&text, PositionEncoding::Utf16).collect();
            assert_eq!(placed.len(), 30_000);
            assert_eq!(placed.last().expect("last token").0.end, text.len() - 3);
            placed
        },
    );
    bench_report("B26", "semantic_decode_10k_lines", ms(took), "ms");
}
