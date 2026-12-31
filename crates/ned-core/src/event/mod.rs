// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The core drains queued events after the command. Veto queries run from a task.

pub mod bus;
pub mod hooks;
pub mod kinds;

pub use self::bus::{
    BufferKinds, EventMirror, Runner, Scope, SubOptions, SubStats, Subscription, Subscriptions, Veto,
    ask_any, ask_callback, buffer_killed, query,
};
pub use self::hooks::{Hook, HookErrors, Resume, run_hooks};
pub use self::kinds::{EventKind, EventName, EventNameError};
use crate::registry::{RegisterError, Registrar};

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
