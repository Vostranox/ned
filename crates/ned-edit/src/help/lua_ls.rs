// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! `help.setup_lua_ls` lets lua-language-server check and complete the configuration.
//! The editor embeds the stubs from `runtime/lua/meta/` for installations without a source tree.
//! `ned-editor --gen-meta` writes `<data>/meta`, which also describes the user's own commands and options.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::CancelToken;
use ned_core::AsyncCx;
use ned_core::command::{Args, CmdError, CmdResult, CommandDef, Handler, Invocation};
use ned_core::files::save::{request, write_in_turn, write_turn};
use ned_core::files::visit::abbreviate;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::Value;
use ned_platform::dirs::Dirs;
use ned_platform::fs::{Bytes, Expect, FileKind, SaveRequest, Vfs};

pub const SETUP: &str = "help.setup_lua_ls";
pub const LUARC: &str = ".luarc.json";

/// Use the Lua version ned ships when the host can't report its runtime.
const DEFAULT_RUNTIME: &str = "Lua 5.4";

/// LuaJIT reports `Lua 5.1` in `_VERSION`, but LuaLS expects `LuaJIT`.
const RUNTIME_PROBE: &str = "return jit and \"LuaJIT\" or _VERSION";

const MAX_BACKUPS: u32 = 999;

pub fn luarc(runtime: &str, libraries: &[PathBuf]) -> String {
    let libraries: Vec<String> = libraries
        .iter()
        .map(|dir| json_string(&dir.to_string_lossy()))
        .collect();
    format!(
        "{{\n  \"$schema\": \"https://raw.githubusercontent.com/LuaLS/vscode-lua/master/setting/schema.json\",\n  \
         \"runtime.version\": {},\n  \
         \"workspace.library\": [{}],\n  \
         \"workspace.checkThirdParty\": false,\n  \
         \"diagnostics.globals\": [\"ned\"]\n}}\n",
        json_string(runtime),
        libraries.join(", ")
    )
}

fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if u32::from(c) < 0x20 => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn runtime_version(core: &AsyncCx) -> String {
    let host = core
        .read(|r| r.editor().reg.hooks.script_host.clone())
        .ok()
        .flatten();
    match host.map(|host| host.eval(core, SETUP, RUNTIME_PROBE)) {
        Some(Ok(Value::Str(version))) => version.to_string(),
        _ => DEFAULT_RUNTIME.to_owned(),
    }
}

pub(crate) enum Kept {
    /// No previous file, or identical contents.
    Nothing,
    Backup(PathBuf),
}

/// Abort on read errors other than `NotFound` to avoid overwriting an unreadable file.
/// Only reuse a `~` backup if it is an independent copy of the current contents.
pub(crate) async fn save_keeping_backup(core: &AsyncCx, path: &Path, text: Bytes) -> Result<Kept, CmdError> {
    let vfs = &core.services().vfs;
    let failed = |err: io::Error| CmdError::user(format!("Cannot write {}: {err}", abbreviate(path)));
    let stat = vfs.stat(path).await.ok();
    let turn = write_turn(core, path, stat.as_ref(), &CancelToken::detached()).await?;
    let kept = match vfs.read(path).await {
        Ok(old) if old == text => return Ok(Kept::Nothing),
        Ok(old) => Kept::Backup(keep_backup(vfs, path, old).await.map_err(failed)?),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Kept::Nothing,
        Err(err) => return Err(failed(err)),
    };
    let request = SaveRequest {
        create_parents: true,
        ..request(core, Expect::Any)?
    };
    write_in_turn(core, path, turn, text, request)
        .await
        .map_err(failed)?;
    Ok(kept)
}

async fn keep_backup(vfs: &Arc<dyn Vfs>, path: &Path, old: Bytes) -> io::Result<PathBuf> {
    for n in 0..=MAX_BACKUPS {
        let backup = if n == 0 {
            with_suffix(path, "~")
        } else {
            with_suffix(path, &format!(".~{n}~"))
        };
        match vfs.write_exclusive(&backup, old.clone(), None).await {
            Ok(()) => return Ok(backup),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                if n == 0
                    && let Ok(stat) = vfs.lstat(&backup).await
                    && stat.kind == FileKind::File
                    && let Some(id) = vfs.stat(&backup).await.ok().and_then(|s| s.id)
                    && let Some(original) = vfs.stat(path).await.ok().and_then(|s| s.id)
                    && original != id
                    && vfs.read(&backup).await.is_ok_and(|contents| contents == old)
                {
                    // An earlier attempt may have written the backup but failed to sync its name.
                    vfs.sync_parent(&backup).await?;
                    return Ok(backup);
                }
            }
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::other(format!(
        "{} has {MAX_BACKUPS} backups already",
        abbreviate(path)
    )))
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(suffix);
    PathBuf::from(name)
}

fn setup(core: AsyncCx, _inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let dirs = core.read(|r| {
            r.editor()
                .ext
                .get::<Dirs>()
                .map(|d| (d.config().to_path_buf(), d.data().to_path_buf()))
        })?;
        let (config, data) =
            dirs.ok_or_else(|| CmdError::user("This editor has no configuration directory"))?;
        let libraries = ned_core::help::lua_libraries(&*core.services().vfs, &data).await?;
        let text = luarc(&runtime_version(&core), &libraries);
        let path = config.join(LUARC);
        let kept = save_keeping_backup(&core, &path, Bytes::from(text.into_bytes())).await?;
        core.update(|cx| {
            let wrote = match kept {
                Kept::Nothing => abbreviate(&path).to_string(),
                Kept::Backup(backup) => {
                    format!("{} (the old one is {})", abbreviate(&path), abbreviate(&backup))
                }
            };
            let libs: Vec<String> = libraries.iter().map(|dir| abbreviate(dir).to_string()).collect();
            cx.editor().message(format!(
                "Wrote {wrote}: lua-language-server reads ned's API from {}",
                libs.join(" and ")
            ));
        })?;
        Ok(())
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(CommandDef::anywhere(
        SETUP,
        "Write .luarc.json in the configuration directory, so lua-language-server knows ned's Lua API.",
        Handler::Async(setup),
    ))?;
    Ok(())
}
