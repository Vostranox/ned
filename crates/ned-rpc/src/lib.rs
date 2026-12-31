// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! JSON-RPC 2.0 for LSP, ned-api and MCP.
//! Parsing leaves `params` and `result` as frame slices for typed decoding.
//! If the reply starts with its request ID, the caller can decode the whole frame in one pass.

pub mod error;
pub mod framing;
pub mod limits;
pub mod message;
pub mod peer;

pub use error::{CloseReason, PeerError, RpcError};
pub use framing::{ByteWriter, Frame, FrameError, FrameWrite};
pub use limits::{Limits, Offload};
pub use message::{CancelField, Dialect, Id, Message, Notification, RawJson, Request};
pub use peer::{Incoming, Peer, PeerConfig, Reply, Unhandled};
