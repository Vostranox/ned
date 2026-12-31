// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `read_key` opens the input gate while it waits. Replayed keys are exempt from the gate timeout.

use std::future::Future;

use mlua::Lua;
use ned_base::{ErrorKind, Kinded};
use ned_core::prompt::{self, Asker};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::feed::{FeedError, InputFeed};

use super::calling_task;
use crate::error::{self, ApiError};

fn read_key(lua: Lua, label: Option<String>) -> impl Future<Output = mlua::Result<String>> {
    let call = calling_task(&lua).and_then(|task| {
        let core = task.core;
        let asker = Asker::for_task(&core, task.cancel)
            .map_err(|err| super::reentrant(&lua, err))?
            .ok_or_else(|| error::raise(&lua, ErrorKind::NotFound, "no frame to read a key in"))?;
        Ok((core, asker))
    });
    async move {
        let (core, asker) = call?;
        let key = prompt::read_key(&core, asker, label.as_deref().unwrap_or(""))
            .await
            .map_err(|err| {
                mlua::Error::external(ApiError {
                    kind: err.kind(),
                    message: err.to_string(),
                })
            })?;
        Ok(key.to_string())
    }
}

fn feed(lua: &Lua, keys: String) -> mlua::Result<usize> {
    let feed = super::core(lua)?
        .read(|r| r.editor().ext.get::<InputFeed>().cloned())
        .map_err(|err| super::reentrant(lua, err))?
        .ok_or_else(|| {
            error::raise(
                lua,
                ErrorKind::Unsupported,
                "ned.input.feed: this editor has no input feed",
            )
        })?;
    feed.keys(&keys).map_err(|err| match err {
        FeedError::Keys(err) => error::raise(lua, ErrorKind::InvalidArgument, err),
        FeedError::Closed { .. } => error::raise(lua, ErrorKind::Cancelled, err),
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "input", |vm| {
        let input = vm.namespace("input")?;
        input.set("read_key", vm.lua().create_async_function(read_key)?)?;
        input.set("feed", vm.lua().create_function(feed)?)
    })
}
