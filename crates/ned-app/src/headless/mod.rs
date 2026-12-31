// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! An isolated editor driven by a fake UI and a manual clock by default.

#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the harness's thread prepares files and waits for processes as a user would"
)]

pub mod ext;
pub mod fakes;
pub mod fixtures;
pub mod harness;
pub mod isolation;
pub mod keys;
pub mod lua;
pub mod screen;
pub mod settle;

pub use self::harness::{ClockMode, Harness, HarnessError, HarnessOpts};
pub use self::settle::Timeout;
