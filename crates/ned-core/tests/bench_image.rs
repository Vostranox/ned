// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a bench stops at its first broken expectation")]

use std::time::{Duration, Instant};

use image::codecs::jpeg::JpegEncoder;
use ned_base::CancelToken;
use ned_base::budget::bench_report;
use ned_core::image::decode::{Sizing, decode};

const RUNS: usize = 5;

/// A `w` × `h` JPEG of a gradient with noise, so that it compresses like a photo.
fn photo_jpeg(w: u32, h: u32) -> Vec<u8> {
    let mut seed = 0x2545_f491_u32;
    let photo = image::RgbImage::from_fn(w, h, |x, y| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        let noise = (seed % 32) as u8;
        image::Rgb([
            (x * 255 / w) as u8 ^ noise,
            (y * 255 / h) as u8,
            noise.wrapping_mul(7),
        ])
    });
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 90)
        .encode_image(&photo)
        .expect("the photo encodes");
    jpeg
}

#[test]
#[ignore = "a bench: cargo xtask bench --report B46"]
fn b46_a_12_megapixel_jpeg_fits_a_window() {
    let jpeg = photo_jpeg(4000, 3000);
    let window = Sizing::Fit {
        width: 1920,
        height: 1080,
    };
    let mut times: Vec<Duration> = Vec::with_capacity(RUNS);
    let mut bytes = 0;
    for _ in 0..RUNS {
        let started = Instant::now();
        let decoded = decode(&jpeg, None, window, 0, &CancelToken::never()).expect("the photo decodes");
        times.push(started.elapsed());
        bytes = decoded.bytes();
    }
    times.sort();
    bench_report(
        "B46",
        "decode_12mp_fit",
        times[RUNS / 2].as_secs_f64() * 1e3,
        "ms",
    );
    bench_report("B46", "decoded_bytes", bytes as f64 / (1024.0 * 1024.0), "MiB");
}
