// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Each harness gets a unique app name and private directories. Arm the test guard even
//! outside the test runner to protect the user's configuration, state and shell history.
//! On drop, the harness tries to remove its private root and fixture unless `NED_KEEP_ISO` is set.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use ned_platform::dirs::{self, Dirs, TEST_APP_PREFIX};
use ned_platform::ipc::instance;
use ned_proc::EnvPolicy;

/// The git identity of the children's home: tests that commit need one, and must never take the user's.
const GITCONFIG: &str = "[user]\n\tname = ned tests\n\temail = tests@ned.invalid\n";

const ISO_DIR: &str = "ned-iso";

#[derive(Debug)]
pub struct Isolation {
    root: PathBuf,
    dirs: Dirs,
    in_home: Option<PathBuf>,
}

impl Isolation {
    pub fn new() -> io::Result<Isolation> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        dirs::arm_test_guard();
        ned_platform::fs::atomic::skip_syncs();
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let package = std::env::var("NED_PACKAGE").unwrap_or_else(|_| "main".to_owned());
        let app = format!("{TEST_APP_PREFIX}{package}-{pid}-{n}");
        // Short names help Unix socket paths fit in sun_path (108 bytes on Linux, 104 on macOS).
        let root = iso_root().join(format!("h{pid}-{n}"));
        let _ = fs::remove_dir_all(&root);
        let dirs = Dirs::under(&root, &app).map_err(io::Error::from)?;
        dirs.create_all()?;
        let isolation = Isolation {
            root,
            dirs,
            in_home: None,
        };
        fs::create_dir_all(isolation.home())?;
        fs::create_dir_all(isolation.root.join("tmp"))?;
        fs::write(isolation.home().join(".gitconfig"), GITCONFIG)?;
        Ok(isolation)
    }

    pub fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    /// Keep the runner's private home so `~` means the same thing to the editor and its children.
    pub fn isolate_children(&self, env: &EnvPolicy) {
        isolate_children_in(&self.root, env);
        // Helpers such as the fake SSH host run locally, even with a runner-provided home.
        for name in ["TMPDIR", "TMP", "TEMP"] {
            env.set_user_var(name, Some(self.root.join("tmp").into_os_string()));
        }
    }

    /// Fixtures in a runner's private home appear as `~/…`. PNG scenes require an empty home.
    pub fn fixture_root(&mut self, in_home: bool) -> PathBuf {
        let Some(home) = runners_home().filter(|_| in_home) else {
            return self.root.clone();
        };
        let dir = home.join(self.root.file_name().unwrap_or(OsStr::new("fixtures")));
        if fs::create_dir(&dir).is_err() {
            return self.root.clone();
        }
        self.in_home = Some(dir.clone());
        dir
    }

    pub fn dirs(&self) -> &Dirs {
        &self.dirs
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

impl Drop for Isolation {
    fn drop(&mut self) {
        // Long runtime paths put sockets outside the private root. Nothing else removes them.
        let _ = fs::remove_dir_all(instance::temp_dir_of(self.dirs.app()));
        if std::env::var_os("NED_KEEP_ISO").is_none() {
            let _ = fs::remove_dir_all(&self.root);
            if let Some(dir) = &self.in_home {
                let _ = fs::remove_dir_all(dir);
            }
            // Use non-recursive removal so other harnesses can keep their roots.
            if let Some(parent) = self
                .root
                .parent()
                .filter(|p| *p == std::env::temp_dir().join(ISO_DIR))
            {
                let _ = fs::remove_dir(parent);
            }
        }
    }
}

/// Unless the runner supplied a private home, isolate shell history and dotfiles too.
/// `HISTFILE` and `ZDOTDIR` can point outside `HOME`. Fish uses `XDG_DATA_HOME`.
pub fn isolate_children_in(root: &Path, env: &EnvPolicy) {
    if runners_home().is_some() {
        return;
    }
    let vars: [(&str, Option<PathBuf>); 7] = [
        ("HISTFILE", None),
        ("HOME", Some(root.join("home"))),
        ("ZDOTDIR", None),
        ("XDG_CONFIG_HOME", Some(root.join("config"))),
        ("XDG_DATA_HOME", Some(root.join("data"))),
        ("XDG_STATE_HOME", Some(root.join("state"))),
        ("XDG_CACHE_HOME", Some(root.join("cache"))),
    ];
    // Use the same layer as `ned.env.set` so scenarios can override these defaults.
    for (name, value) in vars {
        env.set_user_var(name, value.map(OsString::from));
    }
    // Windows programs may use the profile and app data directories independently of `HOME`.
    if ned_platform::RUNNING_ON_WINDOWS {
        let home = root.join("home");
        let windows: [(&str, PathBuf); 3] = [
            ("USERPROFILE", home.clone()),
            ("APPDATA", home.join("AppData").join("Roaming")),
            ("LOCALAPPDATA", home.join("AppData").join("Local")),
        ];
        for (name, value) in windows {
            env.set_user_var(name, Some(value.into_os_string()));
        }
    }
}

/// A custom HOME belongs to the user unless the runner explicitly supplied it.
pub(crate) fn runners_home() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    private_home(
        &home,
        std::env::var_os("NED_TEST_HOME").as_deref(),
        dirs::passwd_home().as_deref(),
    )
}

fn private_home(home: &OsStr, supplied: Option<&OsStr>, account: Option<&Path>) -> Option<PathBuf> {
    (supplied == Some(home) && !on_account_home(Some(home), account)).then(|| PathBuf::from(home))
}

/// Treat missing `HOME` or unknown account details as the user's home. Programs may fall back to it.
pub(crate) fn on_account_home(home: Option<&OsStr>, account: Option<&Path>) -> bool {
    let (Some(home), Some(account)) = (home.filter(|home| !home.is_empty()), account) else {
        return true;
    };
    let canonical = |dir: &Path| fs::canonicalize(dir).unwrap_or_else(|_| dir.to_owned());
    canonical(Path::new(home)) == canonical(account)
}

fn iso_root() -> PathBuf {
    let configured = std::env::var_os("CARGO_TARGET_DIR")
        .and_then(|dir| ned_platform::path::canonical(Path::new(&dir)).ok());
    std::env::current_exe()
        .ok()
        .and_then(|exe| build_root(&exe, configured.as_deref()).map(|dir| dir.join("iso")))
        .unwrap_or_else(|| std::env::temp_dir().join(ISO_DIR))
}

/// Keep fixtures outside the temporary directory, which agents can access without a prompt.
/// Only use a configured build directory if this executable actually lives there.
fn build_root<'a>(exe: &'a Path, configured: Option<&Path>) -> Option<&'a Path> {
    exe.parent()?
        .ancestors()
        .find(|dir| Some(*dir) == configured || dir.file_name().is_some_and(|name| name == "target"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_cargo_target_directory_keeps_the_harness_out_of_system_temp() {
        let target = Path::new("/home/runner/t");
        for binary in ["debug/deps/server-1234", "debug/ned-editor"] {
            assert_eq!(build_root(&target.join(binary), Some(target)), Some(target));
        }
        let default = Path::new("/tree/target");
        assert_eq!(build_root(&default.join("debug/ned-editor"), None), Some(default));
        assert_eq!(build_root(Path::new("/usr/bin/ned-editor"), Some(target)), None);
    }

    #[test]
    fn the_socket_directory_in_the_temporary_directory_goes_with_the_isolation() {
        let isolation = Isolation::new().unwrap();
        let sockets = instance::temp_dir_of(isolation.dirs().app());
        assert!(sockets.starts_with(std::env::temp_dir()));
        fs::create_dir_all(sockets.join("bin")).unwrap();
        fs::write(sockets.join(instance::LOCK_FILE), "").unwrap();
        drop(isolation);
        assert!(!sockets.exists(), "{} is left", sockets.display());
    }

    #[test]
    fn a_custom_home_needs_the_runners_explicit_marker() {
        let custom = OsStr::new("/tmp/custom-home");
        let account = Some(Path::new("/home/u"));
        assert!(private_home(custom, None, account).is_none());
        assert!(private_home(custom, Some(OsStr::new("/other")), account).is_none());
        assert_eq!(
            private_home(custom, Some(custom), account),
            Some(PathBuf::from(custom))
        );
    }

    #[test]
    fn an_account_home_is_never_private() {
        let account = Path::new("/home/u");
        let on = |home: Option<&str>| on_account_home(home.map(OsStr::new), Some(account));
        assert!(on(Some("/home/u")), "a plain `cargo test`");
        assert!(on(None) && on(Some("")), "programs fall back to the account's");
        assert!(
            !on(Some("/tree/target/iso/1-0/home")),
            "a runner's private home stays"
        );
        assert!(
            on_account_home(Some(OsStr::new("/tree/home")), None),
            "an unknown account"
        );
    }
}
