// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Raw libghostty-vt bindings for `ned-vt`'s `ghostty` feature.
//! Keep ENQ and XTVERSION reply bytes alive through the enclosing VT write.
//! The terminal reads these borrowed bytes after the callback returns.
//! `ghostty_type_json()` describes the linked build's packed cell layout.

#![allow(
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    missing_docs,
    unsafe_code,
    clippy::all,
    clippy::pedantic,
    clippy::undocumented_unsafe_blocks,
    clippy::allow_attributes_without_reason,
    rustdoc::all,
    reason = "rust-bindgen output, kept as generated so it can be regenerated"
)]

mod bindings;

pub use bindings::*;
