// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Persistent editor state. Never overwrite a newer format. Back up older versions before rewriting.
//! On Unix, request 0600 for new state files and 0700 for new state directories.
//! Move corrupt documents and journals with bad headers aside. Skip individual bad records on replay.
//! Service tasks run blocking I/O on the CPU pool's I/O class.

pub mod atomic;
pub mod config;
pub mod document;
pub mod journal;
pub mod lock;
pub mod migrate;
pub mod schema;
pub mod service;
pub mod settings_toml;

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use ned_base::{ErrorKind, Kinded};

pub use document::{DocSchema, Document, SaveOutcome};
pub use journal::{Journal, Record, ReplayStats, Seen};
pub use service::{
    DocHandle, HISTORY_LIMIT, HistoryValue, JournalHandle, JournalState, LoadedStores, StoreConfig,
    StoreService,
};

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum StoreError {
    #[error("{path}: {message}")]
    Io {
        path: PathBuf,
        kind: ErrorKind,
        message: String,
    },
    /// A failed batch left `written` complete records on disk.
    #[error("{source}")]
    PartialAppend {
        /// The prefix the caller must not retry.
        written: usize,
        source: Box<StoreError>,
    },
    #[error("{path} is corrupt: {reason}")]
    Corrupt { path: PathBuf, reason: String },
    #[error("{format} version {version} is newer than this ned understands")]
    NewerVersion { format: String, version: u32 },
}

impl Kinded for StoreError {
    fn kind(&self) -> ErrorKind {
        match self {
            StoreError::PartialAppend { source, .. } => source.kind(),
            StoreError::Io { kind, .. } => *kind,
            StoreError::Corrupt { .. } => ErrorKind::Protocol,
            StoreError::NewerVersion { .. } => ErrorKind::ReadOnly,
        }
    }
}

impl StoreError {
    pub fn io(path: &Path, err: &io::Error) -> Self {
        let message = err.to_string();
        let message = match message.rfind(" (os error ") {
            Some(at) if message.ends_with(')') => message[..at].to_owned(),
            _ => message,
        };
        StoreError::Io {
            path: path.to_path_buf(),
            kind: ErrorKind::of_io(err),
            message,
        }
    }

    pub fn corrupt(path: &Path, reason: impl ToString) -> Self {
        StoreError::Corrupt {
            path: path.to_path_buf(),
            reason: reason.to_string(),
        }
    }
}

/// Journal `t` fields and document modification times use seconds since the Unix epoch.
pub fn unix_seconds(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

pub fn from_unix_seconds(seconds: u64) -> Option<SystemTime> {
    SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(seconds))
}

/// Reject an impossible time while decoding, so replay counts the unreadable line.
fn timestamp<'de, D: serde::Deserializer<'de>>(de: D) -> Result<u64, D::Error> {
    let seconds = <u64 as serde::Deserialize>::deserialize(de)?;
    from_unix_seconds(seconds).ok_or_else(|| serde::de::Error::custom("timestamp out of range"))?;
    Ok(seconds)
}
