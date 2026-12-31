// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Claude Code reads the IDE port from `<claude>/ide/<port>.lock` and the token from its JSON.
//! Keep the file and its directory private, including on rewrites.

use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};

use ned_core::registry::{RegisterError, Registrar};
use ned_platform::dirs;
use ned_platform::fs::atomic;
use ned_platform::ipc;
use serde::Serialize;

pub const CONFIG_DIR_VAR: &str = "CLAUDE_CONFIG_DIR";

pub const IDE_NAME: &str = "ned";

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LockContent {
    /// After a crash, Claude uses this PID to remove the stale lockfile.
    pub pid: u32,
    /// Claude sessions outside ned use these roots to decide whether to connect.
    /// Omit non-UTF-8 roots because JSON cannot represent them.
    pub workspace_folders: Vec<String>,
    pub ide_name: String,
    /// Always `ws`: another value makes Claude speak the old SSE transport.
    pub transport: &'static str,
    /// Claude connects through WSL's gateway when this is set.
    pub running_in_windows: bool,
    pub auth_token: String,
}

impl LockContent {
    pub fn new(roots: &[PathBuf], token: &str) -> LockContent {
        LockContent {
            pid: std::process::id(),
            workspace_folders: roots
                .iter()
                .filter_map(|r| r.to_str().map(str::to_owned))
                .collect(),
            ide_name: IDE_NAME.to_owned(),
            transport: "ws",
            running_in_windows: ned_platform::RUNNING_ON_WINDOWS,
            auth_token: token.to_owned(),
        }
    }

    pub fn to_json(&self) -> serde_json::Result<String> {
        serde_json::to_string(self)
    }
}

pub fn config_dir(env: &[(OsString, OsString)]) -> Option<PathBuf> {
    let var = |name: &str| {
        env.iter()
            .find(|(n, _)| n == OsStr::new(name))
            .map(|(_, v)| v)
            .filter(|v| !v.is_empty())
    };
    if let Some(dir) = var(CONFIG_DIR_VAR) {
        return Some(PathBuf::from(dir));
    }
    var("HOME")
        .or_else(|| var("USERPROFILE"))
        .map(|home| Path::new(home).join(".claude"))
}

pub fn lock_dir(config: &Path) -> PathBuf {
    config.join("ide")
}

pub fn path(dir: &Path, port: u16) -> PathBuf {
    dir.join(format!("{port}.lock"))
}

/// Never start the server with a guessable token if system randomness fails.
pub fn token() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
    let mut hex = String::with_capacity(32);
    for byte in bytes {
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

pub fn write(dir: &Path, port: u16, content: &LockContent) -> io::Result<PathBuf> {
    dirs::check_access(dir).map_err(io::Error::other)?;
    ipc::prepare_private_dir(dir)?;
    let file = path(dir, port);
    let json = content.to_json().map_err(io::Error::other)?;
    atomic::write_new(&file, json.as_bytes(), 0o600)?;
    Ok(file)
}

#[expect(
    clippy::disallowed_methods,
    reason = "one unlink on the CPU pool as the editor exits (the IDE server's stop, the agents feature's shutdown)"
)]
pub fn remove(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "the tests write and read a scratch lockfile"
)]
mod tests {
    use super::*;

    #[test]
    fn the_lockfile_is_private_and_rewritten_in_place() {
        let scratch = std::env::temp_dir().join(format!("ned-lockfile-{}", std::process::id()));
        let dir = lock_dir(&scratch);
        let first = LockContent::new(&[PathBuf::from("/a")], "00");
        let file = write(&dir, 4242, &first).expect("written");
        // Outside the Windows profile a directory can inherit access for all authenticated users.
        let private = |path: &Path, bits: u32| {
            if ned_platform::RUNNING_ON_WINDOWS {
                let only = ned_platform::test_tools::private_to_owner(path).expect("its DACL");
                assert_eq!(only, Some(true), "{} is its owner's only", path.display());
            } else {
                let mode = ned_platform::test_tools::mode(path).expect("stat");
                assert_eq!(mode.map(|m| m & 0o777), Some(bits), "{}", path.display());
            }
        };
        private(&file, 0o600);
        private(&dir, 0o700);
        if !ned_platform::RUNNING_ON_WINDOWS {
            ned_platform::test_tools::set_mode(&file, 0o644).expect("stale permissions");
        }
        let second = LockContent::new(&[PathBuf::from("/a"), PathBuf::from("/b")], "00");
        write(&dir, 4242, &second).expect("rewritten");
        let read = std::fs::read_to_string(&file).expect("read");
        assert!(read.contains(r#""workspaceFolders":["/a","/b"]"#), "{read}");
        private(&file, 0o600);
        remove(&file).expect("removed");
        remove(&file).expect("removing twice is fine");
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn a_root_json_cannot_name_is_left_out() {
        let odd = PathBuf::from(ned_platform::test_tools::not_unicode("/p/caf", ""));
        let content = LockContent::new(&[PathBuf::from("/a"), odd], "00");
        assert_eq!(content.workspace_folders, ["/a"]);
        assert!(content.to_json().is_ok());
    }
}
