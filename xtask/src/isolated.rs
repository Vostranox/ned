// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Isolate test homes and desktop sessions. A unique `NED_APPNAME` prevents file handoff
//! to another test or the user's editor.
//! Short directory names help sockets under `XDG_RUNTIME_DIR` fit ned's 100-byte path limit
//! (`ipc::instance::MAX_SOCKET_PATH`). The `sun_path` field holds 108 bytes on Linux and 104 on macOS.

use std::collections::BTreeSet;
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use ned_platform::DESKTOP_SESSION_VARS;

use crate::args::Args;
use crate::repo::Repo;
use crate::report::{self, Status};
use crate::{cache, cmd};

static NEXT: AtomicUsize = AtomicUsize::new(0);

/// Tests that commit need a Git identity independent of the user's.
const GITCONFIG: &str = "[user]\n\tname = ned tests\n\temail = tests@ned.invalid\n";

/// Inherited editor overrides would bypass the private XDG directories.
const EDITOR_DIR_OVERRIDES: [&str; 4] = ["NED_CONFIG_DIR", "NED_STATE_DIR", "NED_DATA_DIR", "NED_CACHE_DIR"];

#[derive(Debug)]
pub struct Isolation {
    root: PathBuf,
    appname: String,
    keep: bool,
}

impl Isolation {
    pub fn new(repo: &Repo) -> Result<Isolation> {
        let pid = std::process::id();
        let package = repo.package_id().unwrap_or_else(|| "main".to_owned());
        let (root, n) = create_unique(&repo.path("target/iso"), &NEXT, |n| format!("{pid}-{n}"))?;
        let isolation = Isolation {
            root,
            appname: format!("ned-test-{package}-{pid}-{n}"),
            keep: false,
        };
        for dir in ["config", "state", "data", "cache", "run", "home", "claude"] {
            let path = isolation.root.join(dir);
            fs::create_dir_all(&path).with_context(|| format!("cannot create {}", path.display()))?;
        }
        // XDG_RUNTIME_DIR must be private to its user (XDG Base Directory specification).
        restrict(&isolation.root.join("run"))?;
        let gitconfig = isolation.root.join("home/.gitconfig");
        fs::write(&gitconfig, GITCONFIG).with_context(|| format!("cannot write {}", gitconfig.display()))?;
        Ok(isolation)
    }

    pub fn keep(&mut self) {
        self.keep = true;
    }

    pub fn appname(&self) -> &str {
        &self.appname
    }

    pub fn dir(&self) -> &Path {
        &self.root
    }

    /// Set any private display or replacement home after applying isolation.
    pub fn apply(&self, cmd: &mut Command) {
        // Resolve cargo and rustup homes before changing `HOME`.
        let real = env::var_os("HOME")
            .or_else(|| env::var_os("USERPROFILE").filter(|_| cfg!(windows)))
            .map(PathBuf::from)
            .unwrap_or_default();
        let cargo_home = cache::chosen("CARGO_HOME").unwrap_or_else(|| real.join(".cargo"));
        let rustup_home = cache::chosen("RUSTUP_HOME").unwrap_or_else(|| real.join(".rustup"));
        let home = self.root.join("home");
        cmd.env("CARGO_HOME", cargo_home)
            .env("RUSTUP_HOME", rustup_home)
            // Inherited paths can send shell history and dotfile reads outside the private home.
            .env_remove("HISTFILE")
            .env_remove("ZDOTDIR")
            .env("NED_TEST_HOME", &home)
            .env("HOME", home)
            .env("CLAUDE_CONFIG_DIR", self.root.join("claude"))
            .env("NED_APPNAME", &self.appname)
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("XDG_RUNTIME_DIR", self.root.join("run"))
            // Unsetting the address can make D-Bus clients autolaunch a session bus.
            .env("DBUS_SESSION_BUS_ADDRESS", "disabled:")
            // Git for Windows can set `core.autocrlf=true` in the system configuration.
            .env("GIT_CONFIG_NOSYSTEM", "1");
        for variable in EDITOR_DIR_OVERRIDES {
            cmd.env_remove(variable);
        }
        // A private HOME alone still lets Git and PowerShell find the user's Windows profile.
        if cfg!(windows) {
            let home = self.root.join("home");
            cmd.env("USERPROFILE", &home)
                .env("APPDATA", home.join("AppData").join("Roaming"))
                .env("LOCALAPPDATA", home.join("AppData").join("Local"));
        }
        // Keep repository discovery from climbing out of `target/` into the checkout.
        if let Some(target) = self.root.parent().and_then(Path::parent) {
            let mut ceilings: Vec<PathBuf> = env::var_os("GIT_CEILING_DIRECTORIES")
                .map(|dirs| env::split_paths(&dirs).collect())
                .unwrap_or_default();
            ceilings.push(target.to_owned());
            if let Ok(joined) = env::join_paths(ceilings) {
                cmd.env("GIT_CEILING_DIRECTORIES", joined);
            }
        }
        for variable in DESKTOP_SESSION_VARS {
            cmd.env_remove(variable);
        }
    }
}

impl Drop for Isolation {
    fn drop(&mut self) {
        // Long runtime paths make ned fall back to sockets in the temp directory.
        // Remove the fallback lock and links even with `--keep`.
        let _ = fs::remove_dir_all(env::temp_dir().join(format!("{}-{}", self.appname, user_id())));
        if self.keep {
            println!("isolated: kept {}", self.root.display());
        } else if let Err(err) = fs::remove_dir_all(&self.root) {
            eprintln!("xtask: cannot remove {}: {err}", self.root.display());
        }
    }
}

/// Skip existing directories because a previous process may have had the same PID.
pub fn create_unique(
    parent: &Path,
    counter: &AtomicUsize,
    name: impl Fn(usize) -> String,
) -> Result<(PathBuf, usize)> {
    fs::create_dir_all(parent).with_context(|| format!("cannot create {}", parent.display()))?;
    loop {
        let n = counter.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(name(n));
        match fs::create_dir(&path) {
            Ok(()) => return Ok((path, n)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e).with_context(|| format!("cannot create {}", path.display())),
        }
    }
}

/// Match ned's per-user directory suffix, including 0 on Windows.
pub(crate) fn user_id() -> &'static str {
    static UID: OnceLock<String> = OnceLock::new();
    UID.get_or_init(|| {
        if cfg!(windows) {
            return "0".to_owned();
        }
        cmd::stdout(Command::new("id").arg("-u"))
            .map(|uid| uid.trim().to_owned())
            .unwrap_or_default()
    })
}

/// An unset `HOME` lets programs fall back to the account's home.
/// The check is skipped when that home is unknown.
pub fn check_home(cmd: &Command) -> Result<()> {
    let Some(account) = account_home() else {
        return Ok(());
    };
    let home = cmd
        .get_envs()
        .find(|(name, _)| *name == "HOME")
        .map_or_else(|| env::var_os("HOME"), |(_, value)| value.map(OsStr::to_owned))
        .filter(|home| !home.is_empty());
    if home.is_some_and(|home| !same_dir(Path::new(&home), account)) {
        return Ok(());
    }
    bail!(
        "`{}` would run with the user's own home {}: runs of ned or tests get a private one (`Isolation::apply`)",
        cmd::describe(cmd),
        account.display()
    )
}

/// xtask links `ned-platform` without `dirs::passwd_home`.
pub fn account_home() -> Option<&'static Path> {
    static HOME: OnceLock<Option<PathBuf>> = OnceLock::new();
    HOME.get_or_init(|| {
        let passwd = fs::read_to_string("/etc/passwd").unwrap_or_default();
        Some(user_id())
            .filter(|uid| !uid.is_empty())
            .and_then(|uid| passwd_home(&passwd, uid))
            .or_else(|| env::var_os("HOME").map(PathBuf::from))
    })
    .as_deref()
}

fn passwd_home(passwd: &str, uid: &str) -> Option<PathBuf> {
    passwd
        .lines()
        .find_map(|entry| match entry.split(':').collect::<Vec<_>>().as_slice() {
            [_, _, id, _, _, home, ..] if *id == uid && !home.is_empty() => Some(PathBuf::from(home)),
            _ => None,
        })
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// These programs write to the user's home independently of CI.
const PROGRAM_DIRS: &[&str] = &[
    ".zen",
    ".cache/zen",
    ".thunderbird",
    ".cache/thunderbird",
    ".config/protonmail",
    ".cache/protonmail",
    ".local/share/protonmail",
    ".cache/Proton",
    ".config/Signal",
    ".local/share/TelegramDesktop",
    ".emacs.d",
    ".config/zed",
    ".local/share/zed",
    ".local/zed.app",
    ".local/share/tmux",
    ".config/fcitx",
    ".config/fcitx5",
    ".config/ibus",
    ".config/mozc",
    ".local/share/gvfs-metadata",
    ".local/share/keyrings",
    ".local/state/wireplumber",
    ".cache/quickshell",
    ".cache/mesa_shader_cache",
    ".cache/fontconfig",
    "Downloads",
];

/// `NED_HOME_CHECK_IGNORE` adds home-relative directories separated as in `PATH`.
#[derive(Debug)]
pub struct HomeWatch {
    home: PathBuf,
    since: SystemTime,
    allowed: Vec<PathBuf>,
}

impl HomeWatch {
    pub fn start(repo: &Repo) -> Option<HomeWatch> {
        let home = account_home()?.to_owned();
        let mut allowed = vec![
            cache::chosen("CARGO_HOME").unwrap_or_else(|| home.join(".cargo")),
            cache::chosen("RUSTUP_HOME").unwrap_or_else(|| home.join(".rustup")),
            cache::root(),
            repo.target_dir(),
            tree_dir(&home, &repo.root),
        ];
        allowed.extend(cache::build_dirs().into_iter().map(|(_, dir)| dir));
        allowed.extend(PROGRAM_DIRS.iter().map(|dir| home.join(dir)));
        if let Some(ignored) = env::var_os("NED_HOME_CHECK_IGNORE") {
            allowed.extend(ignored_dirs(&home, &ignored));
        }
        Some(HomeWatch::over(home, SystemTime::now(), allowed))
    }

    /// An empty path is a prefix of every path and would hide the entire home.
    fn over(home: PathBuf, since: SystemTime, mut allowed: Vec<PathBuf>) -> HomeWatch {
        allowed.retain(|dir| dir.is_absolute());
        HomeWatch { home, since, allowed }
    }

    /// List symlinks without following them. Ignore entries that vanish during the scan.
    pub fn changed(&self) -> HomeScan {
        let (mut changed, mut notes) = (Vec::new(), Vec::new());
        let mut unreadable = |path: &Path, err: std::io::Error| {
            if err.kind() != std::io::ErrorKind::NotFound {
                let shown = path.strip_prefix(&self.home).unwrap_or(path);
                notes.push(format!("~/{}: {err}", shown.display()));
            }
        };
        let mut dirs = vec![self.home.clone()];
        while let Some(dir) = dirs.pop() {
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(err) => {
                    unreadable(&dir, err);
                    continue;
                }
            };
            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(err) => {
                        unreadable(&dir, err);
                        continue;
                    }
                };
                let path = entry.path();
                let Ok(relative) = path.strip_prefix(&self.home) else {
                    continue;
                };
                if self.allowed.iter().any(|dir| path.starts_with(dir)) || own_file(relative) {
                    continue;
                }
                let meta = match entry.metadata() {
                    Ok(meta) => meta,
                    Err(err) => {
                        unreadable(&path, err);
                        continue;
                    }
                };
                if meta.is_dir() {
                    dirs.push(path);
                } else if meta.modified().is_ok_and(|time| time > self.since) {
                    changed.push(relative.to_owned());
                }
            }
        }
        changed.sort();
        notes.sort();
        HomeScan {
            changed,
            unreadable: notes,
        }
    }
}

#[derive(Debug, Default)]
pub struct HomeScan {
    pub changed: Vec<PathBuf>,
    pub unreadable: Vec<String>,
}

/// An empty entry, `.`, `..` or an absolute path could exempt the entire home.
fn ignored_dirs(home: &Path, value: &OsStr) -> Vec<PathBuf> {
    env::split_paths(value)
        .filter(|dir| {
            let plain = dir.components().next().is_some()
                && dir
                    .components()
                    .all(|part| matches!(part, std::path::Component::Normal(_)));
            if !plain {
                eprintln!(
                    "xtask: NED_HOME_CHECK_IGNORE: `{}` is not a directory under the home; ignored",
                    dir.display()
                );
            }
            plain
        })
        .map(|dir| home.join(dir))
        .collect()
}

pub struct TempWatch {
    dirs: Vec<PathBuf>,
    before: BTreeSet<PathBuf>,
}

impl TempWatch {
    pub fn start() -> Result<TempWatch> {
        Self::start_in(&[env::temp_dir()])
    }

    pub(super) fn start_in(dirs: &[PathBuf]) -> Result<TempWatch> {
        Ok(TempWatch {
            before: temp_entries(dirs)?,
            dirs: dirs.to_vec(),
        })
    }

    /// Skip scratch directories belonging to other live runs.
    pub fn new_entries(&self) -> Result<BTreeSet<PathBuf>> {
        Ok(temp_entries(&self.dirs)?
            .difference(&self.before)
            .filter(|path| {
                !path.file_name().and_then(OsStr::to_str).is_some_and(|name| {
                    name.starts_with("ned-")
                        && run_pid(name).is_some_and(|pid| pid != std::process::id() && alive(pid))
                })
            })
            // A concurrent run may have removed its scratch since the listing.
            .filter(|path| path.symlink_metadata().is_ok())
            .cloned()
            .collect())
    }

    pub fn ned_leftovers(&self) -> Result<Vec<PathBuf>> {
        Ok(self
            .new_entries()?
            .into_iter()
            .filter(|path| ned_leftover(path))
            .collect())
    }
}

pub fn ned_leftover(path: &Path) -> bool {
    let uid = user_id();
    path.file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.starts_with("ned-") && !per_user(name, uid))
}

/// Keep in sync with `project.root_markers`. A marker in the temp root can change
/// the project name displayed for every test directory below it.
const ROOT_MARKERS: [&str; 3] = [".git", ".project", ".ned"];

pub fn temp_markers(dir: &Path) -> BTreeSet<PathBuf> {
    ROOT_MARKERS
        .iter()
        .map(|marker| dir.join(marker))
        .filter(|path| path.symlink_metadata().is_ok())
        .collect()
}

/// Poll during each step to catch markers removed before the step ends.
pub struct MarkerWatch {
    dirs: Vec<PathBuf>,
    seen: Arc<Mutex<BTreeSet<PathBuf>>>,
    stop: Arc<AtomicBool>,
}

impl MarkerWatch {
    pub fn start() -> MarkerWatch {
        MarkerWatch::start_in(vec![env::temp_dir()])
    }

    pub(super) fn start_in(dirs: Vec<PathBuf>) -> MarkerWatch {
        let seen = Arc::new(Mutex::new(BTreeSet::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (watched, found, stopped) = (dirs.clone(), Arc::clone(&seen), Arc::clone(&stop));
        thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                found
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .extend(watched.iter().flat_map(|dir| temp_markers(dir)));
                thread::sleep(Duration::from_millis(100));
            }
        });
        MarkerWatch { dirs, seen, stop }
    }

    pub fn now(&self) -> BTreeSet<PathBuf> {
        self.dirs.iter().flat_map(|dir| temp_markers(dir)).collect()
    }

    pub fn step<T>(&self, step: impl FnOnce() -> T) -> (T, Vec<PathBuf>) {
        let before = self.now();
        self.seen.lock().unwrap_or_else(|e| e.into_inner()).clear();
        let out = step();
        let mut seen = std::mem::take(&mut *self.seen.lock().unwrap_or_else(|e| e.into_inner()));
        seen.extend(self.now());
        let came = seen.difference(&before).cloned().collect();
        (out, came)
    }
}

impl Drop for MarkerWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Stay at the top level to avoid reading other processes' files.
fn temp_entries(dirs: &[PathBuf]) -> Result<BTreeSet<PathBuf>> {
    let mut paths = BTreeSet::new();
    for dir in dirs {
        let entries = fs::read_dir(dir)
            .with_context(|| format!("cannot list temporary directory {}", dir.display()))?;
        for entry in entries {
            paths.insert(entry?.path());
        }
    }
    Ok(paths)
}

/// These directories persist by design, including `ned-privileged` for elevated Windows saves.
fn per_user(name: &str, uid: &str) -> bool {
    name.starts_with("ned-dev-")
        || name == "ned-privileged"
        || ["ned", "ned-ssh", "ned-git-host-state"]
            .iter()
            .any(|prefix| name.strip_prefix(prefix).and_then(|rest| rest.strip_prefix('-')) == Some(uid))
}

/// Parse `ned-test-<package>-<pid>-<n>-<uid>` from the end because package names can contain digits.
fn run_pid(name: &str) -> Option<u32> {
    fn number(part: &str) -> Option<&str> {
        (!part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())).then_some(part)
    }
    if name.starts_with("ned-test-") {
        let mut parts = name.rsplit('-');
        let (uid, n, pid) = (parts.next()?, parts.next()?, parts.next()?);
        number(uid)?;
        number(n)?;
        return number(pid)?.parse().ok();
    }
    name.split('-')
        .find_map(number)
        .and_then(|part| part.parse().ok())
}

fn alive(pid: u32) -> bool {
    if cfg!(target_os = "linux") {
        Path::new("/proc").join(pid.to_string()).exists()
    } else if cfg!(unix) {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    } else {
        // `tasklist` exits 0 even without a match.
        Command::new("tasklist")
            .args(["/nh", "/fo", "csv", "/fi", &format!("pid eq {pid}")])
            .output()
            .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\"")))
    }
}

/// Other CI runs can write to sibling copies under the same top-level directory in `home`.
fn tree_dir(home: &Path, root: &Path) -> PathBuf {
    let first = root
        .strip_prefix(home)
        .ok()
        .and_then(|rel| rel.components().next());
    match first {
        Some(first) if root.parent() != Some(home) => home.join(first),
        _ => root.to_owned(),
    }
}

/// The user's editor and `.claude*` files can change independently of CI.
fn own_file(relative: &Path) -> bool {
    let names: Vec<&str> = relative
        .components()
        .map(|c| c.as_os_str().to_str().unwrap_or(""))
        .collect();
    match names.as_slice() {
        // GitHub's runner appends to its own logs throughout the job.
        ["actions-runner", "cached", _, "_diag", ..] => true,
        [first, ..] if first.starts_with(".claude") => true,
        [".config", name, "settings.schema.json"] => name.starts_with("ned"),
        [".cache", name, ..] | [".local", "state" | "share", name, ..] => name.starts_with("ned"),
        _ => false,
    }
}

#[cfg(unix)]
pub(super) fn restrict(dir: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("cannot restrict {}", dir.display()))
}

#[cfg(not(unix))]
pub(super) fn restrict(_: &Path) -> Result<()> {
    Ok(())
}

pub fn run(repo: &Repo, mut args: Args) -> Result<Status> {
    let usage = "usage: isolated [--keep] [--config <dir>] -- <cmd> [args…]";
    let keep = args.flag("keep");
    let config = args.value("config")?;
    let command = args.tail();
    args.finish()?;
    let Some((program, rest)) = command.split_first() else {
        return Err(report::usage(usage));
    };
    let config = config.map(|dir| config_dir(&dir)).transpose()?;
    let mut isolation = Isolation::new(repo)?;
    if keep {
        isolation.keep();
    }
    println!("isolated: NED_APPNAME={}", isolation.appname());
    let mut cmd = Command::new(program);
    cmd.args(rest);
    isolation.apply(&mut cmd);
    if let Some(config) = config {
        println!("isolated: NED_CONFIG_DIR={}", config.display());
        cmd.env("NED_CONFIG_DIR", config);
    }
    check_home(&cmd)?;
    Ok(Status::from_success(cmd::status(&mut cmd)?.success()))
}

/// The child may change directories before loading the configuration.
fn config_dir(dir: &str) -> Result<PathBuf> {
    let path = env::current_dir()
        .context("cannot read the current directory")?
        .join(dir);
    if !path.is_dir() {
        return Err(report::usage(format!(
            "isolated: --config {dir}: no such directory"
        )));
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::time::Duration;

    use super::*;
    use crate::cargo::Build;
    use crate::testdir::TestDir;

    #[test]
    fn a_unique_directory_skips_an_existing_one() {
        let dir = TestDir::new("unique");
        let counter = AtomicUsize::new(0);
        fs::create_dir(dir.path().join("7-0")).unwrap();
        fs::write(dir.path().join("7-0/kept"), "").unwrap();
        let (path, n) = create_unique(dir.path(), &counter, |n| format!("7-{n}")).unwrap();
        assert_eq!((path, n), (dir.path().join("7-1"), 1));
        assert!(dir.path().join("7-0/kept").exists());
    }

    #[test]
    fn the_temporary_directory_check_leaves_out_neds_per_user_directories_and_running_processes() {
        let uid = user_id();
        for name in [
            "ned-dev-1000".to_owned(),
            format!("ned-{uid}"),
            format!("ned-ssh-{uid}"),
            format!("ned-git-host-state-{uid}"),
            "ned-privileged".to_owned(),
        ] {
            assert!(per_user(&name, uid), "{name}");
        }
        for name in [
            "ned-test-main-12-0-1000",
            "ned-spawn-path-12",
            "ned-ssh-x",
            "ned-iso",
        ] {
            assert!(!per_user(name, "1000"), "{name}");
        }
        assert_eq!(run_pid("ned-test-main-123-4-1000"), Some(123));
        assert_eq!(run_pid("ned-test-ws-b1-77-0-1000"), Some(77));
        assert_eq!(
            run_pid("ned-test-utf8-2-77-0-1000"),
            Some(77),
            "a package with a numeric part"
        );
        assert_eq!(run_pid("ned-spawn-path-9"), Some(9));
        assert_eq!(run_pid("ned-iso"), None);
        assert!(alive(std::process::id()) && !alive(u32::MAX - 1));

        let isolation = Isolation::new(&Repo::locate().unwrap()).unwrap();
        let dir = isolation.dir();
        let redirected = dir.join("tmp");
        fs::create_dir(&redirected).unwrap();
        fs::write(dir.join("already-here"), "").unwrap();
        let watch = TempWatch::start_in(&[redirected.clone(), dir.to_owned()]).unwrap();
        let ours = format!("ned-xtask-tempwatch-{}", std::process::id());
        let gone = format!("ned-xtask-tempwatch-{}-1", u32::MAX - 1);
        fs::create_dir(dir.join(&ours)).unwrap();
        fs::create_dir(dir.join(&gone)).unwrap();
        fs::create_dir(dir.join(".git")).unwrap();
        fs::write(redirected.join("plain"), "").unwrap();
        let entries = watch.new_entries().unwrap();
        assert!(entries.contains(&dir.join(".git")) && entries.contains(&redirected.join("plain")));
        assert!(!entries.contains(&dir.join("already-here")));
        assert!(!ned_leftover(&redirected.join("plain")) && !ned_leftover(&dir.join(".git")));
        let added = watch.ned_leftovers().unwrap();
        assert!(
            added.contains(&dir.join(gone)),
            "a dead process's entry: {added:?}"
        );
        assert!(
            added.contains(&dir.join(ours)),
            "this process's own entry: {added:?}"
        );
    }

    fn envs(cmd: &Command) -> Vec<(String, Option<String>)> {
        cmd.get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect()
    }

    #[test]
    fn every_run_gets_a_home_of_its_own_and_keeps_the_build_homes() {
        let repo = Repo::locate().unwrap();
        let isolation = Isolation::new(&repo).unwrap();
        let mut cmd = Command::new("true");
        isolation.apply(&mut cmd);
        let envs = envs(&cmd);
        let value = |var: &str| {
            envs.iter()
                .find(|(k, _)| k == var)
                .and_then(|(_, v)| v.clone())
                .map(PathBuf::from)
        };
        let home = value("HOME").expect("HOME is set");
        assert_eq!(home, isolation.dir().join("home"));
        assert_eq!(value("NED_TEST_HOME").as_ref(), Some(&home));
        assert!(home.is_dir());
        assert!(
            envs.contains(&("HISTFILE".to_owned(), None)),
            "shells keep their history in their home"
        );
        assert!(value("CLAUDE_CONFIG_DIR").is_some_and(|dir| dir.starts_with(isolation.dir())));
        let real = env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        let build_home = |var: &str, dir: &str| cache::chosen(var).unwrap_or_else(|| real.join(dir));
        assert_eq!(value("CARGO_HOME"), Some(build_home("CARGO_HOME", ".cargo")));
        assert_eq!(value("RUSTUP_HOME"), Some(build_home("RUSTUP_HOME", ".rustup")));
        let identity = fs::read_to_string(home.join(".gitconfig")).expect("a git identity");
        assert!(
            identity.contains("name =") && identity.contains("email ="),
            "{identity}"
        );
    }

    fn sources(dir: &Path) -> Vec<(PathBuf, String)> {
        let mut found = Vec::new();
        for entry in fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                found.extend(
                    sources(&path)
                        .into_iter()
                        .map(|(rel, text)| (Path::new(&entry.file_name()).join(rel), text)),
                );
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                found.push((
                    PathBuf::from(entry.file_name()),
                    fs::read_to_string(&path).unwrap(),
                ));
            }
        }
        found
    }

    #[test]
    fn every_runner_that_starts_ned_or_tests_gives_it_the_private_home() {
        // `Build` checks the home itself. Cross-target builds only compile or link tests.
        let exempt = [
            "cmd.rs",
            "cargo.rs",
            "check_targets/mod.rs",
            "check_targets/vt.rs",
        ];
        let repo = Repo::locate().unwrap();
        let mut bare = Vec::new();
        for (file, text) in sources(&repo.path("xtask/src")) {
            let runs = ["[\"test\"", "run_bounded(", "cmd::status("]
                .iter()
                .any(|start| text.contains(start));
            let isolated = text.contains("Isolation::new(") && text.contains(".apply(");
            if runs && !isolated && !exempt.iter().any(|name| file == Path::new(name)) {
                bare.push(file.display().to_string());
            }
        }
        assert!(bare.is_empty(), "runners without `Isolation::apply`: {bare:?}");
    }

    #[test]
    fn a_run_with_the_accounts_own_home_is_refused() {
        let repo = Repo::locate().unwrap();
        let account = account_home().expect("the account has a home");
        let mut cmd = Command::new("true");
        cmd.env("HOME", account);
        let refused = check_home(&cmd).unwrap_err().to_string();
        assert!(refused.contains("own home"), "{refused}");
        cmd.env_remove("HOME");
        assert!(
            check_home(&cmd).is_err(),
            "without HOME, programs fall back to the account's"
        );
        Isolation::new(&repo).unwrap().apply(&mut cmd);
        check_home(&cmd).unwrap();
    }

    #[test]
    fn a_cargo_run_of_tests_with_the_accounts_home_is_refused() {
        let repo = Repo::locate().unwrap();
        let account = account_home().expect("the account has a home");
        // Refused before it starts: cargo would fail on the unknown flag otherwise.
        let mut build = Build::new(&repo, ["test", "--no-such-flag"]).unwrap();
        build.command().env("HOME", account);
        assert!(build.succeeds().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn the_home_watch_lists_files_changed_outside_the_allowed_directories() {
        let repo = Repo::locate().unwrap();
        let isolation = Isolation::new(&repo).unwrap();
        let home = isolation.dir().join("watched");
        let write = |rel: &str| {
            let path = home.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, rel).unwrap();
            path
        };
        let since = SystemTime::now() - Duration::from_secs(60);
        let old = write("old");
        fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(since - Duration::from_secs(60))
            .unwrap();
        for rel in [
            ".profile",
            ".local/share/fish/fish_history",
            ".local/share/zoxide/db.zo",
            ".cargo/registry/index",
            "tree/target/debug/x",
            ".claude.json",
            ".claude/projects/session.jsonl",
            ".config/ned/init.lua",
            ".config/ned/settings.schema.json",
            ".local/state/ned-dev/sessions",
            ".cache/ned/fonts",
            ".config/git/config",
            ".ssh/known_hosts",
            ".zen/profile/cache/a",
            "actions-runner/cached/2.338.2/_diag/Worker.log",
            "actions-runner/cached/2.338.2/_diag/pages/job.log",
            "actions-runner/cached/2.338.2/other",
        ] {
            write(rel);
        }
        // The checkout changes during CI. Only the link itself should appear in the scan.
        std::os::unix::fs::symlink(&repo.root, home.join("link")).unwrap();
        let mut allowed = [".cargo", "tree", ".zen"].map(|dir| home.join(dir)).to_vec();
        allowed.extend([PathBuf::new(), PathBuf::from(".")]);
        let changed = HomeWatch::over(home.clone(), since, allowed).changed().changed;
        let expected = [
            ".config/git/config",
            ".config/ned/init.lua",
            ".local/share/fish/fish_history",
            ".local/share/zoxide/db.zo",
            ".profile",
            ".ssh/known_hosts",
            "actions-runner/cached/2.338.2/other",
            "link",
        ];
        assert_eq!(changed, expected.map(PathBuf::from));

        use std::os::unix::fs::PermissionsExt;
        let locked = home.join("locked");
        write("locked/inside");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let allowed = [".cargo", "tree", ".zen"].map(|dir| home.join(dir)).to_vec();
        let scan = HomeWatch::over(home.clone(), since, allowed).changed();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        if running_as_root() {
            return; // root reads it anyway
        }
        assert!(
            scan.unreadable.iter().any(|note| note.starts_with("~/locked:")),
            "{:?}",
            scan.unreadable
        );
    }

    #[cfg(unix)]
    fn running_as_root() -> bool {
        user_id() == "0"
    }

    #[test]
    fn a_run_cannot_see_the_desktop_session_or_the_users_systemd_unit() {
        // An inherited INVOCATION_ID would send the clipboard keeper through systemd-run.
        let repo = Repo::locate().unwrap();
        let isolation = Isolation::new(&repo).unwrap();
        let mut cmd = Command::new(ned_platform::test_tools::posix_sh());
        cmd.args([
            "-c",
            "echo \"${DISPLAY-unset} ${WAYLAND_DISPLAY-unset} $DBUS_SESSION_BUS_ADDRESS ${INVOCATION_ID-unset}\"",
        ]);
        cmd.env("INVOCATION_ID", "the outer scope's");
        isolation.apply(&mut cmd);
        let seen = cmd::stdout(&mut cmd).unwrap();
        assert_eq!(seen.trim(), "unset unset disabled: unset");
    }
}
