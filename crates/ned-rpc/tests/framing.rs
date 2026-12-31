// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use futures_util::StreamExt;
use futures_util::stream;
use ned_rpc::framing::content_length::{self, ContentLengthDecoder};
use ned_rpc::framing::ndjson::{self, NdjsonDecoder};
use ned_rpc::framing::{FrameWrite, decode_chunks};
use ned_rpc::{Frame, FrameError, Limits};
use proptest::prelude::*;
use tokio::io::AsyncWriteExt;
use tokio_util::bytes::Bytes;
use tokio_util::codec::Decoder;

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime starts")
}

async fn wire(frames: &[Frame], content_length: bool) -> Vec<u8> {
    async fn write_all(mut writer: impl FrameWrite, frames: &[Frame]) -> impl FrameWrite {
        for frame in frames {
            writer
                .write_frame(frame)
                .await
                .expect("a vector takes every frame");
        }
        writer.shutdown().await.expect("a vector shuts down");
        writer
    }
    let mut out = Vec::new();
    if content_length {
        write_all(content_length::writer(&mut out), frames).await;
    } else {
        write_all(ndjson::writer(&mut out), frames).await;
    }
    out
}

async fn read_back<D>(wire: &[u8], sizes: &[usize], decoder: D) -> Vec<Result<Bytes, String>>
where
    D: Decoder<Item = Bytes, Error = FrameError> + Send,
{
    let mut chunks = Vec::new();
    let mut rest = wire;
    let mut size = sizes.iter().copied().cycle();
    while !rest.is_empty() {
        let take = size.next().unwrap_or(1).clamp(1, rest.len());
        chunks.push(Bytes::copy_from_slice(&rest[..take]));
        rest = &rest[take..];
    }
    decode_chunks(stream::iter(chunks), decoder)
        .map(|frame| frame.map_err(|error| error.to_string()))
        .collect()
        .await
}

fn json_text() -> impl Strategy<Value = String> {
    let leaf = prop_oneof![
        any::<i64>().prop_map(|n| serde_json::json!(n)),
        "\\PC{0,40}".prop_map(|s| serde_json::json!(s)),
        any::<bool>().prop_map(|b| serde_json::json!(b)),
        Just(serde_json::Value::Null),
    ];
    let value = leaf.prop_recursive(3, 24, 4, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(serde_json::Value::Array),
            prop::collection::btree_map("[a-z]{1,6}", inner, 0..4)
                .prop_map(|map| serde_json::Value::Object(map.into_iter().collect())),
        ]
    });
    value.prop_map(|v| v.to_string())
}

proptest! {
    #[test]
    fn frames_survive_any_chunking(
        messages in prop::collection::vec(json_text(), 1..12),
        sizes in prop::collection::vec(1usize..64, 1..8),
        split_at in any::<prop::sample::Index>(),
    ) {
        let frames: Vec<Frame> = messages
            .iter()
            .enumerate()
            .map(|(i, text)| {
                // Exercise multipart frames with pre-encoded values.
                if i % 2 == 0 || text.len() < 2 {
                    Frame::new(Bytes::copy_from_slice(text.as_bytes()))
                } else {
                    let cut = split_at.index(text.len() - 1) + 1;
                    let bytes = Bytes::copy_from_slice(text.as_bytes());
                    Frame::from_parts(bytes.slice(..cut), bytes.slice(cut..), Bytes::new())
                }
            })
            .collect();
        let expected: Vec<Result<Bytes, String>> =
            messages.iter().map(|m| Ok(Bytes::copy_from_slice(m.as_bytes()))).collect();
        let runtime = runtime();
        for content_length in [true, false] {
            let read = runtime.block_on(async {
                let wire = wire(&frames, content_length).await;
                if content_length {
                    read_back(&wire, &sizes, ContentLengthDecoder::new(1 << 20)).await
                } else {
                    read_back(&wire, &sizes, NdjsonDecoder::new(1 << 20)).await
                }
            });
            prop_assert_eq!(&read, &expected, "content length: {}", content_length);
        }
    }
}

#[tokio::test]
async fn readers_apply_the_limits() {
    let (mut near, far) = tokio::io::duplex(1024);
    let limits = Limits {
        max_message: 8,
        ..Limits::API
    };
    let mut frames = ndjson::reader(far, &limits);
    near.write_all(b"[1,2,3]\n[1,2,3,4,5,6]\n").await.unwrap();
    assert_eq!(
        frames.next().await.unwrap().unwrap(),
        Bytes::from_static(b"[1,2,3]")
    );
    assert!(matches!(
        frames.next().await,
        Some(Err(FrameError::TooLarge { limit: 8 }))
    ));
    assert!(frames.next().await.is_none(), "nothing follows an error");
    let (mut near, far) = tokio::io::duplex(1024);
    let mut frames = content_length::reader(far, &limits);
    near.write_all(b"Content-Length: 9\r\n\r\n").await.unwrap();
    assert!(matches!(
        frames.next().await,
        Some(Err(FrameError::TooLarge { limit: 8 }))
    ));
}
