// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! An empty `NED_APPNAME` or relative `NED_*_DIR` leaves the default in effect.
//! The test guard protects both `$HOME` and the account home so a sandboxed `HOME`
//! cannot hide the user's real directories.
//! Resolve paths without creating directories. IPC sets up the runtime directory at first use.

#![allow(
    unsafe_code,
    reason = "getuid(2) and getpwuid_r(3) have no safe wrapper; the calls are confined here"
)]

use std::ffi::OsString;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use etcetera::base_strategy::BaseStrategy;
use ned_base::{ErrorKind, Kinded};
use parking_lot::Mutex;

pub const RELEASE_APP: &str = "ned";

/// Keep development builds separate from daily use.
pub const DEBUG_APP: &str = "ned-dev";

/// An application name with this prefix arms the test guard.
pub const TEST_APP_PREFIX: &str = "ned-test-";

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DirsError {
    #[error("cannot locate the home directory")]
    NoHome,
    #[error("NED_APPNAME `{0}` is not a usable application name")]
    BadAppName(String),
    #[error("test build: {} belongs to the user's own ned or Claude; use the harness's private directories", .0.display())]
    Forbidden(PathBuf),
}

impl Kinded for DirsError {
    fn kind(&self) -> ErrorKind {
        match self {
            DirsError::NoHome => ErrorKind::NotFound,
            DirsError::BadAppName(_) => ErrorKind::InvalidArgument,
            DirsError::Forbidden(_) => ErrorKind::PermissionDenied,
        }
    }
}

impl From<DirsError> for io::Error {
    fn from(e: DirsError) -> Self {
        let kind = match e {
            DirsError::NoHome => io::ErrorKind::NotFound,
            DirsError::BadAppName(_) => io::ErrorKind::InvalidInput,
            DirsError::Forbidden(_) => io::ErrorKind::PermissionDenied,
        };
        io::Error::new(kind, e)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dirs {
    app: String,
    config_base: PathBuf,
    config: PathBuf,
    state: PathBuf,
    shared_locks: PathBuf,
    data: PathBuf,
    cache: PathBuf,
    runtime: PathBuf,
}

impl Dirs {
    pub fn from_env() -> Result<Dirs, DirsError> {
        let base = etcetera::choose_base_strategy().map_err(|_| DirsError::NoHome)?;
        Self::resolve(&base, |name| std::env::var_os(name))
    }

    pub fn resolve(
        base: &impl BaseStrategy,
        var: impl Fn(&str) -> Option<OsString>,
    ) -> Result<Dirs, DirsError> {
        let app = match var("NED_APPNAME").filter(|v| !v.is_empty()) {
            Some(name) => app_name(name)?,
            None => default_app().to_owned(),
        };
        if app.starts_with(TEST_APP_PREFIX) {
            arm_test_guard();
        }
        let pick = |name: &str, default: PathBuf| {
            var(name)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .unwrap_or_else(|| default.join(&app))
        };
        let config_base = base.config_dir();
        let state_base = base.state_dir().unwrap_or_else(|| base.cache_dir().join("state"));
        let dirs = Dirs {
            config: pick("NED_CONFIG_DIR", config_base.clone()),
            config_base,
            shared_locks: state_base.join("ned-locks"),
            state: pick("NED_STATE_DIR", state_base),
            data: pick("NED_DATA_DIR", base.data_dir()),
            cache: pick("NED_CACHE_DIR", base.cache_dir()),
            runtime: base
                .runtime_dir()
                .map_or_else(|| private_temp(&app), |dir| dir.join(&app)),
            app,
        };
        dirs.paths().try_for_each(check_access)?;
        Ok(dirs)
    }

    pub fn under(root: &Path, app: &str) -> Result<Dirs, DirsError> {
        let app = app_name(OsString::from(app))?;
        // Tests build their editors here without the harness, which would otherwise arm the guard.
        if app.starts_with(TEST_APP_PREFIX) {
            arm_test_guard();
        }
        let dirs = Dirs {
            config_base: root.join("config"),
            config: root.join("config").join(&app),
            state: root.join("state").join(&app),
            shared_locks: root.join("state/ned-locks"),
            data: root.join("data").join(&app),
            cache: root.join("cache").join(&app),
            runtime: root.join("run").join(&app),
            app,
        };
        dirs.paths().try_for_each(check_access)?;
        Ok(dirs)
    }

    /// A restarted server must keep its socket where clients look, even across desktop sessions.
    pub fn with_runtime(self, runtime: PathBuf) -> Result<Dirs, DirsError> {
        check_access(&runtime)?;
        Ok(Dirs { runtime, ..self })
    }

    pub fn app(&self) -> &str {
        &self.app
    }

    pub fn config(&self) -> &Path {
        &self.config
    }

    /// The user's configuration base, independent of ned's own directory override.
    pub(crate) fn config_base(&self) -> &Path {
        &self.config_base
    }

    pub fn state(&self) -> &Path {
        &self.state
    }

    /// Private locks for files shared across application names and state overrides.
    pub fn shared_locks(&self) -> &Path {
        &self.shared_locks
    }

    pub fn data(&self) -> &Path {
        &self.data
    }

    /// The editor must tolerate losing the cache at any time.
    pub fn cache(&self) -> &Path {
        &self.cache
    }

    /// Keep short for the Unix socket path limit.
    pub fn runtime(&self) -> &Path {
        &self.runtime
    }

    /// Blocking. Call at startup or from the I/O class, never on the core.
    pub fn create_all(&self) -> io::Result<()> {
        create_dir(&self.config, 0o755)?;
        create_dir(&self.data, 0o755)?;
        self.create_private()?;
        create_dir(&self.runtime, 0o700)
    }

    /// Create both before writers can leave permissions to the umask. Existing modes are preserved.
    /// Attempt both even if the first fails.
    pub fn create_private(&self) -> io::Result<()> {
        let state = create_dir(&self.state, 0o700);
        let cache = create_dir(&self.cache, 0o700);
        state.and(cache)
    }

    fn paths(&self) -> impl Iterator<Item = &Path> {
        [&self.config, &self.state, &self.data, &self.cache, &self.runtime]
            .into_iter()
            .map(PathBuf::as_path)
    }
}

pub fn default_app() -> &'static str {
    if cfg!(debug_assertions) {
        DEBUG_APP
    } else {
        RELEASE_APP
    }
}

fn app_name(name: OsString) -> Result<String, DirsError> {
    let name = name
        .into_string()
        .map_err(|raw| DirsError::BadAppName(raw.to_string_lossy().into_owned()))?;
    let mut components = Path::new(&name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(part)), None) if part == name.as_str() => Ok(name),
        _ => Err(DirsError::BadAppName(name)),
    }
}

fn private_temp(app: &str) -> PathBuf {
    std::env::temp_dir().join(format!("{app}-{}", user_id()))
}

#[cfg(unix)]
pub(crate) fn user_id() -> u32 {
    // SAFETY: getuid(2) has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

#[cfg(not(unix))]
pub(crate) fn user_id() -> u32 {
    0
}

#[cfg(unix)]
fn create_dir(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    check_access(path)?;
    std::fs::DirBuilder::new().recursive(true).mode(mode).create(path)
}

#[cfg(not(unix))]
fn create_dir(path: &Path, _mode: u32) -> io::Result<()> {
    check_access(path)?;
    std::fs::create_dir_all(path)
}

static GUARD_ARMED: AtomicBool = AtomicBool::new(false);

static EXTRA_HOMES: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Arm before resolving any directory. The guard stays armed for the life of the process.
pub fn arm_test_guard() {
    GUARD_ARMED.store(true, Ordering::SeqCst);
}

pub fn test_guard_armed() -> bool {
    cfg!(test) || GUARD_ARMED.load(Ordering::SeqCst)
}

/// Test the guard on a scratch home so a regression cannot write to the user's files.
pub fn protect_home(home: &Path) {
    let home = absolute_lexical(home);
    let mut extra = EXTRA_HOMES.lock();
    if !extra.contains(&home) {
        extra.push(home);
    }
}

/// With the test guard armed, compare absolute paths lexically against protected directories.
pub fn check_access(path: &Path) -> Result<(), DirsError> {
    if !test_guard_armed() {
        return Ok(());
    }
    // A project scan checks every path on both stat and read. Path components already
    // ignore redundant separators and dots. Parent steps and Windows prefixes need normalization.
    let normalized =
        (crate::RUNNING_ON_WINDOWS || !path.is_absolute() || path.to_str().is_none_or(|s| s.contains("..")))
            .then(|| absolute_lexical(path));
    let path = normalized.as_deref().unwrap_or(path);
    let protected = user_homes().iter().any(|home| is_protected(home, path))
        || EXTRA_HOMES.lock().iter().any(|home| is_protected(home, path));
    if protected {
        return Err(DirsError::Forbidden(path.to_owned()));
    }
    Ok(())
}

fn is_protected(home: &Path, path: &Path) -> bool {
    let Ok(rest) = path.strip_prefix(home) else {
        return false;
    };
    let mut parts = rest.iter();
    let names: [&str; 3] = std::array::from_fn(|_| parts.next().and_then(|s| s.to_str()).unwrap_or(""));
    match names {
        [".claude" | ".claude.json", ..] => true,
        [".config", name, _] | [".local", "state", name] => name.starts_with("ned"),
        #[cfg(windows)]
        ["AppData", "Roaming" | "Local", name] => name.to_ascii_lowercase().starts_with("ned"),
        _ => false,
    }
}

fn user_homes() -> &'static [PathBuf] {
    static HOMES: OnceLock<Vec<PathBuf>> = OnceLock::new();
    HOMES.get_or_init(|| {
        let mut homes: Vec<PathBuf> = Vec::new();
        let env_home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute());
        // Windows' profile, where the default directories live (`AppData`).
        #[cfg(windows)]
        let env_home = env_home.into_iter().chain(
            std::env::var_os("USERPROFILE")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute()),
        );
        for home in env_home.into_iter().chain(passwd_home()) {
            let home = absolute_lexical(&home);
            if !homes.contains(&home) {
                homes.push(home);
            }
        }
        homes
    })
}

#[cfg(unix)]
pub fn passwd_home() -> Option<PathBuf> {
    use std::ffi::{CStr, OsStr};
    use std::os::unix::ffi::OsStrExt;

    let mut buf = vec![0 as libc::c_char; 16 * 1024];
    // SAFETY: `passwd` is plain data (integers and pointers); all-zero is a valid value to be overwritten.
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut found: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: every pointer is valid for the call: `entry` and `found` are live locals, and `buf` is a
    // writable buffer of `buf.len()` bytes; getpwuid_r stores the entry's strings in `buf`.
    let rc = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            &mut entry,
            buf.as_mut_ptr(),
            buf.len(),
            &mut found,
        )
    };
    if rc != 0 || found.is_null() || entry.pw_dir.is_null() {
        return None;
    }
    // SAFETY: on success `pw_dir` points to a NUL-terminated string inside `buf`, which is still alive.
    let dir = unsafe { CStr::from_ptr(entry.pw_dir) };
    let dir = PathBuf::from(OsStr::from_bytes(dir.to_bytes()));
    dir.is_absolute().then_some(dir)
}

#[cfg(not(unix))]
pub fn passwd_home() -> Option<PathBuf> {
    None
}

pub fn home() -> Option<PathBuf> {
    let var = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    var("HOME")
        .or_else(|| if cfg!(windows) { var("USERPROFILE") } else { None })
        .map(crate::path::into_shown)
}

#[cfg(windows)]
struct LaunchDirs {
    cwd: PathBuf,
    system_drive: Option<PathBuf>,
}

#[cfg(windows)]
static LAUNCH: OnceLock<LaunchDirs> = OnceLock::new();

#[cfg(windows)]
pub(crate) fn system_drive_dir() -> Option<&'static Path> {
    LAUNCH.get()?.system_drive.as_deref()
}

/// Use the launch directory for file arguments and child jobs even after changing directory.
pub fn launch_dir() -> std::io::Result<PathBuf> {
    #[cfg(windows)]
    if let Some(launch) = LAUNCH.get() {
        return Ok(launch.cwd.clone());
    }
    std::env::current_dir()
}

/// Release the Windows handle to the launch directory before starting editor threads.
pub fn release_working_directory() -> std::io::Result<()> {
    #[cfg(windows)]
    if LAUNCH.get().is_none() {
        let cwd = std::env::current_dir()?;
        let root = system_drive_root()?;
        // Changing to C:\ also changes what C:name means for later input.
        // Only that drive and the launch drive need saving.
        let system_drive = root
            .components()
            .next()
            .filter(|_| !cwd.starts_with(&root))
            .map(|prefix| {
                let drive = Path::new(prefix.as_os_str());
                std::path::absolute(drive).unwrap_or_else(|_| drive.to_owned())
            });
        std::env::set_current_dir(root)?;
        LAUNCH.get_or_init(|| LaunchDirs { cwd, system_drive });
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn system_drive_root() -> io::Result<PathBuf> {
    let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into()));
    system
        .ancestors()
        .last()
        .filter(|root| root.is_absolute())
        .map(Path::to_owned)
        .ok_or_else(|| io::Error::other("no system drive root"))
}

fn absolute_lexical(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        launch_dir().unwrap_or_default().join(path)
    };
    crate::path::lexical(&joined)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    struct Fixed(PathBuf);

    impl BaseStrategy for Fixed {
        fn home_dir(&self) -> &Path {
            &self.0
        }

        fn config_dir(&self) -> PathBuf {
            self.0.join("cfg")
        }

        fn data_dir(&self) -> PathBuf {
            self.0.join("share")
        }

        fn cache_dir(&self) -> PathBuf {
            self.0.join("cache")
        }

        fn state_dir(&self) -> Option<PathBuf> {
            Some(self.0.join("state"))
        }

        fn runtime_dir(&self) -> Option<PathBuf> {
            Some(self.0.join("run"))
        }
    }

    fn vars(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let map: HashMap<String, OsString> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), OsString::from(v)))
            .collect();
        move |name| map.get(name).cloned()
    }

    #[cfg(unix)]
    #[test]
    fn state_and_cache_are_made_private_and_nothing_else_is_made() {
        use std::os::unix::fs::PermissionsExt;
        let root = crate::test_tools::Scratch::new("dirs-private").unwrap();
        let dirs = Dirs::under(&root, "ned-test-private").unwrap();
        dirs.create_private().unwrap();
        for dir in [dirs.state(), dirs.cache()] {
            let mode = std::fs::metadata(dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", dir.display());
        }
        assert!(!dirs.config().exists() && !dirs.data().exists() && !dirs.runtime().exists());
    }

    #[test]
    fn unusable_application_names_are_refused() {
        let base = Fixed(PathBuf::from("/x"));
        for bad in ["a/b", "..", ".", "demo/", "demo/."] {
            let err = Dirs::resolve(&base, vars(&[("NED_APPNAME", bad)])).unwrap_err();
            assert!(matches!(err, DirsError::BadAppName(_)), "{bad}");
        }
    }

    #[test]
    fn the_guard_protects_the_users_own_directories() {
        let home = Path::new("/home/u");
        for path in [
            "/home/u/.config/ned",
            "/home/u/.config/ned-dev/init.lua",
            "/home/u/.config/ned-test-dirs-1/x",
            "/home/u/.local/state/ned/history.jsonl",
            "/home/u/.claude",
            "/home/u/.claude/settings.json",
            "/home/u/.claude.json",
        ] {
            assert!(is_protected(home, Path::new(path)), "{path}");
        }
        for path in [
            "/home/u/.config/nvim/init.lua",
            "/home/u/.cache/ned/zig",
            "/home/u/.local/share/ned",
            "/home/u/src/ned/.config/ned",
            "/tmp/.config/ned",
        ] {
            assert!(!is_protected(home, Path::new(path)), "{path}");
        }
    }

    #[test]
    fn guard_decisions_match_normalized_paths() {
        let home = std::env::temp_dir().join("guard-equivalence");
        protect_home(&home);
        for relative in [
            ".config//./ned/init.lua",
            "src/../.local/state/ned-dev/deep/file",
            ".claude/../src/file",
            "src/./nested/.config/ned/init.lua",
            ".claude.json",
            ".config/ned..dev",
        ] {
            let path = home.join(relative);
            let protected = is_protected(&absolute_lexical(&home), &absolute_lexical(&path));
            assert_eq!(check_access(&path).is_err(), protected, "{}", path.display());
        }
    }
}
