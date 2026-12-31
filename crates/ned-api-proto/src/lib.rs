// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Wire types and client for ned-api v1. Keep editor types out of the protocol.

pub mod client;
pub mod errors;
pub mod events;
pub mod frame;
pub mod handoff;
pub mod methods;
pub mod schema;
pub mod usage;

/// Bump only for breaking changes.
pub const PROTOCOL_VERSION: u32 = 1;
