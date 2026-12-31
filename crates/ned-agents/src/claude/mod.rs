// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

pub mod bundle;
pub mod hooks;
pub mod ide_server;
pub mod lockfile;
pub mod mcp;
pub mod registry;

use std::ffi::OsString;
use std::path::PathBuf;
use std::rc::Rc;

use ned_base::{BufferId, SessionId, TermId, ViewId};
use ned_core::event::{EventKind, Scope, Subscription};
use ned_core::option::opt;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::{Callback, Value};
use ned_core::{CmdError, Cx, Editor};
use ned_platform::dirs::{self, Dirs, TEST_APP_PREFIX};

ned_core::declare_options! {
    /// Whether ned offers itself to Claude Code: the IDE server's lockfile, `CLAUDE_CODE_SSE_PORT` and the
    /// plugin bundle in `CLAUDE_CODE_PLUGIN_DIRS` for ned's terminals, and the session registry's watch.
    /// Read at startup.
    pub INTEGRATION: bool = "agents.claude.integration", default true, scopes GLOBAL;
}

pub(crate) fn on(reg: &mut Registrar<'_>, kind: EventKind, f: fn(&mut Cx<'_>)) {
    let callback = move |cx: &mut Cx<'_>, _: &[Value]| -> Result<Value, CmdError> {
        f(cx);
        Ok(Value::Nil)
    };
    let owner = reg.unit();
    reg.on(Subscription {
        id: Default::default(),
        kind,
        priority: 0,
        scope: Scope::Global,
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(callback)),
        owner,
    });
}

pub(crate) fn terminal_buffer(ed: &Editor, term: TermId) -> Option<BufferId> {
    ned_term::manager::terminals(ed)
        .into_iter()
        .find(|(_, shared)| shared.id() == term)
        .map(|(b, _)| b)
}

pub(crate) fn session_of_terminal(ed: &Editor, term: TermId) -> Option<SessionId> {
    crate::hub::session_in(ed, terminal_buffer(ed, term)?)
}

/// Tests must neither advertise to the user's Claude nor read its sessions.
pub fn config_dir_for(dirs: &Dirs, env: &[(OsString, OsString)]) -> Option<PathBuf> {
    config_dir_of(dirs, env, dirs::test_guard_armed())
}

fn config_dir_of(dirs: &Dirs, env: &[(OsString, OsString)], guarded: bool) -> Option<PathBuf> {
    if guarded || dirs.app().starts_with(TEST_APP_PREFIX) {
        return Some(dirs.data().join("claude"));
    }
    lockfile::config_dir(env)
}

pub fn start(cx: &mut Cx<'_>) {
    if !opt(cx.editor(), INTEGRATION, BufferId::default(), ViewId::default()) {
        return;
    }
    let env = std::sync::Arc::clone(&cx.services().env);
    let config = cx
        .editor()
        .ext
        .get::<Dirs>()
        .and_then(|dirs| config_dir_for(dirs, env.base()));
    let options = ide_server::IdeOptions {
        lock_dir: config.as_deref().map(lockfile::lock_dir),
        export: true,
    };
    if let Err(err) = ide_server::start(cx, options) {
        cx.editor().report_error("claude", &err);
    }
    bundle::regenerate(cx);
    if let Some(config) = config {
        registry::watch(cx, registry::dir(&config));
        crate::resume::warm(cx, config);
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    on(reg, EventKind::StartupIdle, start);
    Ok(())
}
