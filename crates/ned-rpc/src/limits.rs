// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use ned_base::{CancelToken, Cancelled, CpuPool, Prio};
use serde::de::DeserializeOwned;
use tokio_util::bytes::Bytes;

use crate::error::{PeerError, RpcError};
use crate::message::{self, RawJson};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// An oversized incoming message closes the connection. An oversized reply is replaced with
    /// a `too_large` error, assuming the remote has the same byte limit.
    pub max_message: usize,
    /// Requests count until their answer is queued. Excess requests get `busy`.
    pub max_in_flight: usize,
    /// Senders wait for room except `try_notify`. The same limits bound the error overflow.
    pub queue_messages: usize,
    /// A message larger than the byte limit waits until the queue is empty.
    pub queue_bytes: usize,
}

impl Limits {
    pub const API: Limits = Limits {
        max_message: 16 << 20,
        max_in_flight: 64,
        queue_messages: 2048,
        queue_bytes: 8 << 20,
    };

    /// Language servers, whose replies (workspace symbols, semantic tokens) can be larger.
    pub const LSP: Limits = Limits {
        max_message: 64 << 20,
        ..Limits::API
    };
}

impl Default for Limits {
    fn default() -> Self {
        Limits::API
    }
}

/// A typed decode costs about three validating scans. Allow four to stay within the
/// service worker's 100 µs budget.
const DECODE_COST: usize = 4;

#[derive(Clone, Debug)]
pub struct Offload {
    pool: Option<CpuPool>,
    threshold: usize,
    prio: Prio,
}

impl Offload {
    pub const LARGE_MESSAGE: usize = 64 * 1024;

    pub fn inline() -> Self {
        Self {
            pool: None,
            threshold: usize::MAX,
            prio: Prio::Interactive,
        }
    }

    /// Use interactive priority because the user waits for completions and API reads.
    pub fn on(pool: CpuPool) -> Self {
        Self {
            pool: Some(pool),
            threshold: Self::LARGE_MESSAGE,
            prio: Prio::Interactive,
        }
    }

    /// Typed decodes use a quarter of this threshold.
    #[must_use]
    pub fn with_threshold(mut self, bytes: usize) -> Self {
        self.threshold = bytes;
        self
    }

    #[must_use]
    pub fn with_prio(mut self, prio: Prio) -> Self {
        self.prio = prio;
        self
    }

    pub fn offloads(&self, len: usize) -> bool {
        self.pool.is_some() && len > self.threshold
    }

    /// An already cancelled token prevents `f` from running. Pool work may still be running
    /// when a later cancellation returns [`Cancelled`].
    pub async fn run<T, F>(&self, len: usize, tok: &CancelToken, f: F) -> Result<T, Cancelled>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        tok.check()?;
        match &self.pool {
            Some(pool) if len > self.threshold => pool.run(self.prio, tok.clone(), move |_| f()).await,
            _ => Ok(f()),
        }
    }

    pub async fn decode<T>(&self, raw: RawJson, tok: &CancelToken) -> Result<T, PeerError>
    where
        T: DeserializeOwned + Send + 'static,
    {
        let work = raw.len().saturating_mul(DECODE_COST);
        self.run(work, tok, move || raw.decode::<T>())
            .await?
            .map_err(PeerError::Decode)
    }

    /// Absent parameters decode as `null`, so `()` and `Option` fit methods without parameters.
    pub async fn params<T>(&self, params: Option<RawJson>, tok: &CancelToken) -> Result<T, RpcError>
    where
        T: DeserializeOwned + Send + 'static,
    {
        let raw = params.unwrap_or_else(RawJson::null);
        match self.decode(raw, tok).await {
            Ok(value) => Ok(value),
            Err(PeerError::Decode(error)) => Err(RpcError::invalid_params(error)),
            Err(PeerError::Cancelled) => Err(RpcError::cancelled()),
            Err(error) => Err(RpcError::internal(error)),
        }
    }

    pub(crate) async fn decode_reply<T>(&self, frame: Bytes, tok: &CancelToken) -> Result<T, PeerError>
    where
        T: DeserializeOwned + Send + 'static,
    {
        let work = frame.len().saturating_mul(DECODE_COST);
        self.run(work, tok, move || message::decode_reply::<T>(&frame))
            .await?
    }
}

impl Default for Offload {
    fn default() -> Self {
        Self::inline()
    }
}
