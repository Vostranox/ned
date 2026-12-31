// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The LSP engine runs one server per workspace root and configuration.
//! Editor integration lives in `ned-code`.

pub mod encoding;
pub mod error;
pub mod handlers;
pub mod log;
pub mod progress;
pub mod registry;
pub mod remote;
pub mod requests;
pub mod semantic;
pub mod server;
pub mod service;
pub mod sync;
pub mod uri;

pub use encoding::{PositionEncoding, PositionWalker};
pub use error::LspError;
pub use handlers::{ClientDelegate, InactiveRegionsParams, NoDelegate, ServerEvent};
pub use log::{LogEntry, LogKind};
pub use lsp_types;
pub use ned_rpc::RawJson;
pub use progress::{Progress, ProgressKind};
pub use registry::{Registry, ServerSpec};
pub use server::{ServerHandle, ServerPhase, ServerStatus, Timeouts};
pub use service::{LspConfig, LspService};
pub use sync::{DocSync, LspRange, SyncBatch, SyncKind};
pub use uri::{Uri, UriError};
