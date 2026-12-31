// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::sync::Arc;

use ned_base::{ErrorKind, Kinded};
use ned_rpc::{CloseReason, PeerError, RpcError};

#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum LspError {
    #[error("{server} is not running: {reason}")]
    NotRunning {
        server: Arc<str>,
        /// `NotFound` if the server executable is missing.
        kind: ErrorKind,
        reason: Arc<str>,
    },
    #[error("{server} is busy")]
    Timeout { server: Arc<str> },
    #[error(transparent)]
    Remote(RpcError),
    /// For pending requests the peer tries to send `$/cancelRequest`.
    #[error("cancelled")]
    Cancelled,
    #[error("the connection to {server} ended: {reason}")]
    Closed { server: Arc<str>, reason: CloseReason },
    #[error("cannot decode the answer of {server}: {message}")]
    Decode { server: Arc<str>, message: String },
    #[error("cannot encode the message: {0}")]
    Encode(String),
}

impl LspError {
    pub(crate) fn from_peer(server: &Arc<str>, error: PeerError) -> Self {
        match error {
            PeerError::Remote(mut error) => {
                if error.message.len() > crate::log::ENTRY_LIMIT {
                    error.message = crate::log::cut(&error.message, crate::log::ENTRY_LIMIT).to_owned();
                }
                error.data = error
                    .data_kind()
                    .and_then(ErrorKind::from_name)
                    .map(|kind| serde_json::json!({"kind": kind.as_str()}));
                LspError::Remote(error)
            }
            PeerError::Cancelled => LspError::Cancelled,
            PeerError::Closed(reason) => LspError::Closed {
                server: Arc::clone(server),
                reason,
            },
            PeerError::QueueFull => LspError::Closed {
                server: Arc::clone(server),
                reason: CloseReason::Stalled,
            },
            PeerError::Encode(error) => LspError::Encode(error.to_string()),
            PeerError::Decode(error) => LspError::Decode {
                server: Arc::clone(server),
                message: error.to_string(),
            },
        }
    }
}

impl Kinded for LspError {
    fn kind(&self) -> ErrorKind {
        match self {
            LspError::NotRunning { kind, .. } => *kind,
            LspError::Timeout { .. } => ErrorKind::Timeout,
            LspError::Remote(error) => error.kind(),
            LspError::Cancelled => ErrorKind::Cancelled,
            LspError::Closed { reason, .. } => reason.kind(),
            LspError::Decode { .. } => ErrorKind::Protocol,
            LspError::Encode(_) => ErrorKind::InvalidArgument,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_errors_keep_bounded_text_and_kind_without_the_payload() {
        let mut error = RpcError::method_not_found("x");
        error.message = "界".repeat(1_000_000);
        error.data = Some(serde_json::json!({"payload": vec![1; 100_000]}));
        let err = LspError::from_peer(&Arc::from("test"), PeerError::Remote(error));
        assert_eq!(err.kind(), ErrorKind::NotFound);
        let LspError::Remote(remote) = err else {
            panic!("expected a remote error")
        };
        assert!(remote.message.len() <= crate::log::ENTRY_LIMIT);
        assert!(remote.data.is_none());
        let named = RpcError::new(ErrorKind::Timeout, "remote timeout");
        let err = LspError::from_peer(&Arc::from("test"), PeerError::Remote(named));
        assert_eq!(err.kind(), ErrorKind::Timeout);
    }
}
