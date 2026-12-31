// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! ned's terminals load the plugin bundle without changing the user's Claude settings.
//! `UserPromptSubmit` runs synchronously so ned can checkpoint before the model runs.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use ned_base::{CancelToken, Prio};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, Cx};
use ned_platform::dirs::Dirs;
use ned_platform::fs::SaveRequest;
use ned_platform::fs::atomic;
use ned_platform::ipc;
use ned_proc::Reach;
use serde_json::{Value as Json, json};

/// Claude Code ≥ 2.1.280 separates directories with `:` (`;` on Windows).
pub const PLUGIN_DIRS_VAR: &str = "CLAUDE_CODE_PLUGIN_DIRS";

const SKILL: &str = include_str!("../../../ned-cli/skill/SKILL.md");

const COMMAND: &str = "${CLAUDE_PLUGIN_ROOT}/bin/ned";

/// Event, matcher, timeout in seconds (`None` runs asynchronously).
const HOOKS: [(&str, Option<&str>, Option<u32>); 8] = [
    ("SessionStart", Some("startup|resume|clear|compact|fork"), Some(5)),
    ("UserPromptSubmit", None, Some(10)),
    ("PermissionRequest", None, None),
    ("Notification", None, None),
    ("PostToolUse", Some("Edit|Write|MultiEdit|NotebookEdit"), None),
    ("Stop", None, None),
    ("StopFailure", None, None),
    ("SessionEnd", None, Some(2)),
];

pub fn dir(data: &Path) -> PathBuf {
    data.join("integrations").join("claude")
}

pub fn hooks_json() -> Json {
    let mut hooks = serde_json::Map::new();
    for (event, matcher, timeout) in HOOKS {
        let mut hook = json!({ "type": "command", "command": COMMAND, "args": ["hook", "claude", event] });
        match timeout {
            Some(seconds) => hook["timeout"] = json!(seconds),
            None => hook["async"] = json!(true),
        }
        let mut entry = json!({ "hooks": [hook] });
        if let Some(matcher) = matcher {
            entry["matcher"] = json!(matcher);
        }
        hooks.insert(event.to_owned(), json!([entry]));
    }
    json!({ "hooks": hooks })
}

pub fn files(version: &str) -> Vec<(&'static str, String)> {
    let name = ned_platform::PRODUCT_NAME;
    let plugin = json!({
        "name": "ned",
        "displayName": format!("{name} editor integration"),
        "version": version,
        "description": format!("Reports Claude Code lifecycle to {name} and teaches Claude the ned CLI"),
    });
    let mcp = json!({ "mcpServers": { "ned": { "command": COMMAND, "args": ["mcp"] } } });
    vec![
        (".claude-plugin/plugin.json", format!("{plugin:#}\n")),
        ("hooks/hooks.json", format!("{:#}\n", hooks_json())),
        ("skills/ned/SKILL.md", SKILL.to_owned()),
        (".mcp.json", format!("{mcp:#}\n")),
    ]
}

/// Claude puts the bundle's `bin` directory on the Bash tool's `PATH`.
pub fn write(dir: &Path, cli: &Path) -> io::Result<()> {
    let request = SaveRequest {
        create_parents: true,
        new_file_mode: Some(0o644),
        replace_protected: true,
        ..SaveRequest::default()
    };
    for (relative, text) in files(env!("CARGO_PKG_VERSION")) {
        atomic::save_named(&dir.join(relative), text.as_bytes(), &request)?;
    }
    let bin = dir.join("bin");
    ipc::prepare_private_dir(&bin)?;
    // `ned.exe` on Windows, which runs a program from PATH only by a name with its suffix.
    ipc::link(cli, &bin.join(format!("ned{}", std::env::consts::EXE_SUFFIX)))
}

pub fn plugin_dirs(dir: &Path, base: &[(OsString, OsString)]) -> Option<OsString> {
    let theirs = base
        .iter()
        .find(|(name, _)| name == PLUGIN_DIRS_VAR)
        .map(|(_, value)| value.as_os_str())
        .unwrap_or_default();
    let mut dirs = vec![dir.to_path_buf()];
    dirs.extend(std::env::split_paths(theirs).filter(|d| !d.as_os_str().is_empty() && d != dir));
    std::env::join_paths(dirs).ok()
}

pub fn regenerate(cx: &mut Cx<'_>) {
    let Some(data) = cx
        .editor()
        .ext
        .get::<Dirs>()
        .map(|dirs| dirs.data().to_path_buf())
    else {
        return;
    };
    let Some(api) = ned_api::server::server(cx.editor()) else {
        return;
    };
    cx.spawn(
        ned_core::runtime::TaskScope::Detached,
        "claude bundle",
        move |core| {
            Box::pin(async move {
                if let Err(err) = offer(&core, &api, &dir(&data)).await {
                    tracing::warn!(target: "ned_agents", %err, "no Claude plugin bundle");
                }
            })
        },
    );
}

async fn offer(core: &AsyncCx, api: &ned_api::server::ApiServer, dir: &Path) -> io::Result<()> {
    let endpoint = api.ready().await.map_err(io::Error::other)?;
    let cli = endpoint
        .cli
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no thin client next to the editor"))?;
    let sv = core.services();
    let target = dir.to_path_buf();
    sv.cpu
        .run(Prio::Io, CancelToken::detached(), move |_| write(&target, &cli))
        .await
        .map_err(|_| io::Error::other("cancelled"))??;
    let value = plugin_dirs(dir, sv.env.base());
    sv.env.export(PLUGIN_DIRS_VAR, value, Reach::TERMINALS);
    Ok(())
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
