// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `cargo xtask bench` reads the `NED-BENCH` line from `decode_5000_items`.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::fmt;
use std::hint::black_box;
use std::time::{Duration, Instant};

use lsp_types::{CompletionItem, CompletionList, CompletionResponse};
use ned_base::budget::bench_report;
use ned_rpc::PeerError;
use ned_rpc::message;
use serde::de::value::{MapAccessDeserializer, SeqAccessDeserializer};
use serde::de::{DeserializeOwned, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::json;
use tokio_util::bytes::Bytes;

#[path = "fixtures/completion.rs"]
mod completion;

use completion::item;

const ITEMS: usize = 5_000;
const ID: i64 = 7;

/// Keep timed decodes dominant in the instruction count measured by `perf-ab`.
const RUNS: usize = 25;

/// The id must precede the result to exercise one-pass decoding.
fn completion_reply() -> Bytes {
    let list = json!({"isIncomplete": false, "items": (0..ITEMS).map(item).collect::<Vec<_>>()});
    let reply = json!({"jsonrpc": "2.0", "id": ID, "result": list});
    Bytes::from(serde_json::to_vec(&reply).expect("the reply is JSON"))
}

/// Match the LSP engine's shape dispatch. The untagged enum would buffer the entire result.
struct Completion(Option<CompletionResponse>);

impl<'de> Deserialize<'de> for Completion {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(Shape)
    }
}

struct Shape;

impl<'de> Visitor<'de> for Shape {
    type Value = Completion;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a completion list, completion items or null")
    }

    fn visit_unit<E>(self) -> Result<Completion, E> {
        Ok(Completion(None))
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Completion, A::Error> {
        let list = CompletionList::deserialize(MapAccessDeserializer::new(map))?;
        Ok(Completion(Some(CompletionResponse::List(list))))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Completion, A::Error> {
        let items = Vec::<CompletionItem>::deserialize(SeqAccessDeserializer::new(seq))?;
        Ok(Completion(Some(CompletionResponse::Array(items))))
    }
}

fn items(completion: Option<CompletionResponse>) -> usize {
    match black_box(completion) {
        Some(CompletionResponse::List(list)) => list.items.len(),
        Some(CompletionResponse::Array(items)) => items.len(),
        None => 0,
    }
}

fn median(frame: &Bytes, decode: impl Fn(Bytes) -> usize) -> Duration {
    let mut times: Vec<Duration> = (0..RUNS)
        .map(|_| {
            let frame = frame.clone();
            let start = Instant::now();
            let items = decode(black_box(frame));
            let took = start.elapsed();
            assert_eq!(items, ITEMS);
            took
        })
        .collect();
    times.sort();
    times[RUNS / 2]
}

fn one_pass<T: DeserializeOwned>(frame: &Bytes) -> Result<T, PeerError> {
    assert_eq!(message::reply_id(frame), Some(ID));
    message::decode_reply(frame)
}

fn by_shape(frame: Bytes) -> usize {
    let Completion(completion) = one_pass(&frame).expect("a completion result");
    items(completion)
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e3
}

#[test]
#[ignore = "bench: cargo xtask bench --report B26"]
fn b26_decode_5000_items() {
    let frame = completion_reply();
    bench_report("B26", "decode_5000_items", ms(median(&frame, by_shape)), "ms");
}
