// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! ned records the session automatically as crash insurance and restores it at startup according to
//! `session.restore` (default `never`).

pub mod doc;
pub mod recipe;
pub mod record;
pub mod restore;

use std::sync::Arc;

use crate::option::OptType;
use crate::registry::{RegisterError, Registrar};

/// The event fired after a restore with the counts of tabs and buffers it brought back.
pub const RESTORED_EVENT: &str = "session.restored";

crate::declare_options! {
    /// What ned restores at startup: `never` (`\[session.restore]` brings the last session
    /// back at any time), `after_crash` (only when the last run ended without a clean exit), `always`.
    pub RESTORE: Arc<str> = "session.restore", default Arc::from("never"), scopes GLOBAL,
        type OptType::Enum(Arc::from([Arc::from("never"), Arc::from("after_crash"), Arc::from("always")]));
    /// Resume agents when restoring a session. On by default. Showing a saved ACP conversation reconnects
    /// it even if `agents.use_acp` excludes the agent for new starts. A terminal runs its validated resume
    /// command or offers the agent's command in a fresh shell. When off, terminals open as plain shells
    /// and ACP conversations stay stopped with their drafts. Use `\[agents.acp_retry]` to reconnect.
    pub RESUME_AGENTS: bool = "session.resume_agents", default true, scopes GLOBAL;
    /// Whether the session keeps the text of scratch buffers (their directory is always kept).
    pub SAVE_SCRATCH: bool = "session.save_scratch", default false, scopes GLOBAL | BUFFER;
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)
}
