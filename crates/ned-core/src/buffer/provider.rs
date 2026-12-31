// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! [`crate::list::provider`] tags refreshes by generation so newer refreshes cancel older ones.

use std::borrow::Cow;

use futures_util::future::LocalBoxFuture;
use ned_base::BufferId;

use crate::command::def::CmdError;
use crate::cx::AsyncCx;
use crate::registry::{RegisterError, Registrar};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Refresh {
    User,
    Watch,
    Rerun,
    /// The buffer became visible after its content went stale.
    Shown,
}

/// Called without an editor borrow so Lua can implement it.
pub trait BufferProvider {
    fn refresh(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        why: Refresh,
    ) -> LocalBoxFuture<'static, Result<(), CmdError>>;

    fn describe(&self) -> Cow<'static, str>;
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
