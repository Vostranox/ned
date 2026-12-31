// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Streaming parsers keep partial records between chunks. Scan only new bytes for delimiters.

pub mod blame;
pub mod diff;
pub mod log;
pub mod progress;
pub mod quoted_path;
pub mod refs;
pub mod sequencer;
pub mod status_v2;

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}
