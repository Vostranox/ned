// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Scenarios run in a separate Lua state so the quit interrupt reaches only editor code.
//! `ned_app::headless::ext` provides the extensions. `ned/test.lua` adds expectations.

pub mod api;
pub mod core;
pub mod git;
pub mod lsp;
pub mod proc;
pub mod term;

use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use mlua::Lua;
use mlua::chunk::ChunkMode;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::Value;

use crate::embed;

/// After typing keys, wait for the editor to go quiet. Commands waiting on the manual clock
/// may still be pending.
pub trait TestDriver {
    /// Bare words expand to individual characters unless they name a single key.
    fn keys(&self, spec: &str) -> Result<(), String>;

    /// Replayed input holds the input gate without a timeout.
    fn replay(&self, spec: &str) -> Result<(), String>;

    fn type_text(&self, text: &str);

    /// Runs until the editor is quiet. With a manual clock, advances to each sleeper in turn
    /// for up to a minute of virtual time.
    fn settle(&self);

    fn advance(&self, by: Duration);

    /// Fire the interrupt before sending the quit key when busy or holding the gate.
    fn interrupt(&self);

    /// Interrupt from another thread so a runaway command can't block it.
    fn interrupt_when_busy(&self, busy: Duration) -> Box<dyn PendingInterrupt>;

    /// Write the startup file and load it as a unit. Return its report on rollback.
    fn config(&self, name: &str, source: &[u8]) -> Result<(), String>;

    /// Run the scheme under its own `Scheme` unit as at startup.
    fn scheme(&self, name: &str) -> Result<(), String>;

    /// Write under the project fixture and return the absolute path for editor code.
    fn file(&self, path: &str, contents: &[u8]) -> Result<PathBuf, String>;

    /// Open through the current binding, which may be absent in this view.
    fn open(&self, path: &str) -> Result<(), String>;

    /// Workspace root, independent of the build's target directory.
    fn root(&self) -> PathBuf;

    /// Evaluates `code` in the editor's VM and returns its first value.
    fn lua(&self, code: &str) -> Result<Value, String>;

    fn buffer(&self, name: &str) -> Option<String>;

    fn screen(&self) -> String;

    fn echo(&self) -> Option<String>;

    /// `NED_BLESS=1` replaces the scenario's golden screen.
    fn expect_screen(&self, name: &str) -> Result<(), String>;

    /// Holds the frame currently shown while the core keeps running, or resumes taking frames.
    fn hold_snapshots(&self, holding: bool);

    /// Include the current snapshot first.
    fn record_cursor(&self);

    /// Reading the recorded lines stops recording.
    fn cursor_lines(&self) -> Vec<String>;

    /// Include the current snapshot first.
    fn record_screens(&self);

    /// Reading the recorded screens stops recording.
    fn screens(&self) -> Vec<String>;

    /// Include styles in the selected window's rows.
    fn record_rows(&self);

    /// The renderer's row hashes for each recorded frame, in display order.
    fn row_hashes(&self) -> Vec<Vec<i64>>;

    fn publishes(&self) -> u64;

    fn wakeups(&self) -> u64;

    fn ext(&self, area: &str, call: &str, args: Vec<Value>) -> Result<Value, String>;
}

pub trait PendingInterrupt {
    /// The binding when the interrupt was armed.
    fn key(&self) -> &str;

    fn fired_at(&self) -> Option<Instant>;
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ScenarioError(pub String);

impl From<mlua::Error> for ScenarioError {
    fn from(err: mlua::Error) -> Self {
        ScenarioError(err.to_string())
    }
}

pub fn run_scenario(name: &str, source: &str, driver: Rc<dyn TestDriver>) -> Result<(), ScenarioError> {
    let lua = Lua::new();
    let t = lua.create_table()?;
    core::add(&lua, &t, &driver)?;
    api::add(&lua, &t, &driver)?;
    git::add(&lua, &t, &driver)?;
    lsp::add(&lua, &t, &driver)?;
    proc::add(&lua, &t, &driver)?;
    term::add(&lua, &t, &driver)?;
    let ned = lua.create_table()?;
    ned.set("test", &t)?;
    lua.globals().set("ned", ned)?;
    embed::load(&lua, "ned/test.lua", "@ned/test.lua")
        .ok_or_else(|| ScenarioError("the ned.test helpers are not embedded".to_owned()))??
        .call::<()>(&t)?;
    lua.load(source)
        .set_name(format!("@{name}"))
        .set_mode(ChunkMode::Text)
        .exec()?;
    Ok(())
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
