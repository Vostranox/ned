// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::fmt;

use ned_base::{ErrorKind, Kinded};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::framing::FrameError;

pub mod code {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;
    pub const APPLICATION_ERROR: i64 = -32000;
    pub const SERVER_NOT_INITIALIZED: i64 = -32002;
    pub const REQUEST_CANCELLED: i64 = -32800;
    pub const CONTENT_MODIFIED: i64 = -32801;
    pub const SERVER_CANCELLED: i64 = -32802;
    pub const REQUEST_FAILED: i64 = -32803;
}

/// ned-api clients rely on `data.kind` in errors we send.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct RpcError {
    pub code: i64,
    /// A short description, lower case without a trailing period.
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self::with_code(code_of(kind), kind, message)
    }

    pub fn with_code(code: i64, kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: Some(json!({ "kind": kind.as_str() })),
        }
    }

    pub fn parse_error(why: impl fmt::Display) -> Self {
        Self::with_code(
            code::PARSE_ERROR,
            ErrorKind::Protocol,
            format!("parse error: {why}"),
        )
    }

    pub fn invalid_request(why: impl fmt::Display) -> Self {
        Self::with_code(
            code::INVALID_REQUEST,
            ErrorKind::Protocol,
            format!("invalid request: {why}"),
        )
    }

    pub fn method_not_found(method: &str) -> Self {
        Self::with_code(
            code::METHOD_NOT_FOUND,
            ErrorKind::NotFound,
            format!("method not found: {method}"),
        )
    }

    pub fn invalid_params(why: impl fmt::Display) -> Self {
        Self::with_code(
            code::INVALID_PARAMS,
            ErrorKind::InvalidArgument,
            format!("invalid params: {why}"),
        )
    }

    pub fn internal(why: impl fmt::Display) -> Self {
        Self::with_code(code::INTERNAL_ERROR, ErrorKind::Internal, why.to_string())
    }

    pub fn cancelled() -> Self {
        Self::with_code(code::REQUEST_CANCELLED, ErrorKind::Cancelled, "request cancelled")
    }

    /// Remote `data.kind` values can fall outside [`ErrorKind`] (`events_lost`, `agent_blocked`).
    pub fn data_kind(&self) -> Option<&str> {
        self.data.as_ref()?.get("kind")?.as_str()
    }
}

impl Kinded for RpcError {
    fn kind(&self) -> ErrorKind {
        self.data_kind()
            .and_then(ErrorKind::from_name)
            .unwrap_or_else(|| kind_of_code(self.code))
    }
}

fn code_of(kind: ErrorKind) -> i64 {
    match kind {
        ErrorKind::Cancelled | ErrorKind::Quit => code::REQUEST_CANCELLED,
        ErrorKind::InvalidArgument => code::INVALID_PARAMS,
        ErrorKind::Protocol => code::INVALID_REQUEST,
        ErrorKind::Internal => code::INTERNAL_ERROR,
        _ => code::APPLICATION_ERROR,
    }
}

fn kind_of_code(code: i64) -> ErrorKind {
    match code {
        code::PARSE_ERROR | code::INVALID_REQUEST => ErrorKind::Protocol,
        code::METHOD_NOT_FOUND => ErrorKind::NotFound,
        code::INVALID_PARAMS => ErrorKind::InvalidArgument,
        code::REQUEST_CANCELLED | code::SERVER_CANCELLED => ErrorKind::Cancelled,
        code::CONTENT_MODIFIED => ErrorKind::Conflict,
        code::SERVER_NOT_INITIALIZED => ErrorKind::Busy,
        _ => ErrorKind::Internal,
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PeerError {
    #[error("the connection ended: {0}")]
    Closed(CloseReason),
    #[error(transparent)]
    Remote(RpcError),
    /// The caller's token was cancelled. The peer posts a cancel notification for a queued request
    /// still waiting for its answer.
    #[error("cancelled")]
    Cancelled,
    #[error("the outgoing queue is full")]
    QueueFull,
    #[error("cannot encode the message: {0}")]
    Encode(#[source] serde_json::Error),
    #[error("cannot decode the message: {0}")]
    Decode(#[source] serde_json::Error),
}

impl From<ned_base::Cancelled> for PeerError {
    fn from(_: ned_base::Cancelled) -> Self {
        PeerError::Cancelled
    }
}

impl Kinded for PeerError {
    fn kind(&self) -> ErrorKind {
        match self {
            PeerError::Closed(reason) => reason.kind(),
            PeerError::Remote(error) => error.kind(),
            PeerError::Cancelled => ErrorKind::Cancelled,
            PeerError::QueueFull => ErrorKind::Busy,
            PeerError::Encode(_) => ErrorKind::InvalidArgument,
            PeerError::Decode(_) => ErrorKind::Protocol,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CloseReason {
    Local,
    Eof,
    TooLarge {
        limit: usize,
    },
    Protocol(String),
    /// The error queue overflowed, suggesting the remote stopped reading.
    Stalled,
    Io {
        kind: ErrorKind,
        message: String,
    },
}

impl fmt::Display for CloseReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CloseReason::Local => f.write_str("this side closed it"),
            CloseReason::Eof => f.write_str("the remote ended its stream"),
            CloseReason::TooLarge { limit } => write!(f, "a message exceeded the limit of {limit} bytes"),
            CloseReason::Protocol(why) => write!(f, "protocol error: {why}"),
            CloseReason::Stalled => f.write_str("the remote stopped reading"),
            CloseReason::Io { message, .. } => f.write_str(message),
        }
    }
}

impl Kinded for CloseReason {
    fn kind(&self) -> ErrorKind {
        match self {
            CloseReason::Local => ErrorKind::Cancelled,
            CloseReason::Eof => ErrorKind::Io,
            CloseReason::TooLarge { .. } => ErrorKind::TooLarge,
            CloseReason::Protocol(_) => ErrorKind::Protocol,
            CloseReason::Stalled => ErrorKind::Busy,
            CloseReason::Io { kind, .. } => *kind,
        }
    }
}

impl From<FrameError> for CloseReason {
    fn from(error: FrameError) -> Self {
        match error {
            FrameError::TooLarge { limit } => CloseReason::TooLarge { limit },
            FrameError::Malformed(why) => CloseReason::Protocol(why),
            FrameError::Io(error) => CloseReason::Io {
                kind: ErrorKind::of_io(&error),
                message: error.to_string(),
            },
        }
    }
}
