// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Detached server startup and login items. Login items and their status checks block,
//! so run them off the core.

pub mod macos;
pub mod systemd;
pub mod windows;

use std::ffi::OsString;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::dirs::{Dirs, test_guard_armed};
use crate::env::login;
use crate::fs::{local, ops};
use crate::ipc::{self, Endpoint, Probe};

pub const FG_DAEMON: &str = "--fg-daemon";

/// The client will request the first window over the API.
pub const CLIENT_FRAME: &str = "--client-frame";

pub const INVOCATION_ID: &str = "INVOCATION_ID";

/// Detached servers ignore SIGHUP and keep it from their children.
pub const DETACHED_ENV: &str = "NED_SERVER_DETACHED";

pub const LOG: &str = "server.log";

pub fn log_path(dirs: &Dirs) -> PathBuf {
    dirs.state().join(LOG)
}

fn log_output(log: &Path) -> io::Result<(Stdio, Stdio)> {
    let out = ops::open_log(log)?;
    let err = out.try_clone()?;
    Ok((out.into(), err.into()))
}

/// Returns the pid and whether output goes to `log`. [`FG_DAEMON`] and [`CLIENT_FRAME`]
/// both skip the startup window.
pub fn start_detached(
    gui: &Path,
    args: &[OsString],
    log: &Path,
    env: &[(OsString, OsString)],
) -> io::Result<(u32, bool)> {
    let bare = args
        .iter()
        .take_while(|arg| arg.as_encoded_bytes().starts_with(b"-") && *arg != "--")
        .any(|arg| arg == "-Q" || arg == "--bare");
    let output = if bare {
        None
    } else {
        log_output(log)
            .inspect_err(|err| {
                let _ = writeln!(io::stderr(), "ned: cannot write {}: {err}", log.display());
            })
            .ok()
    };
    let logged = output.is_some();
    let (out, err) = output.unwrap_or_else(|| (Stdio::null(), Stdio::null()));
    let mut command = Command::new(gui);
    command
        .current_dir(crate::dirs::launch_dir()?)
        .args(args)
        .env(DETACHED_ENV, "1")
        // Nothing waits for a detached server: its restarts hand over (`proc::replace_process`).
        .env_remove(crate::proc::CLIENT_WAITS_ENV)
        .env_remove(crate::proc::RESTART_WAITER_ENV)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err);
    crate::env::for_child_command(&mut command);
    new_session(&mut command);
    let child = ned_base::spawn_lock::spawn(&mut command)?;
    Ok((child.id(), logged))
}

/// How long the caller allows for startup after the login environment is ready.
pub const START_LIMIT: Duration = Duration::from_secs(5);

fn start_limit(launch: login::Launch) -> Duration {
    if login::needs_import(launch) {
        START_LIMIT + login::TIMEOUT
    } else {
        START_LIMIT
    }
}

/// A restarting server or one started by another client can need a login shell
/// even when this client already has its environment.
pub fn other_start_limit() -> Duration {
    start_limit(login::Launch {
        terminal: false,
        by_init: true,
    })
}

/// The token distinguishes a successor from a later process with the same pid.
#[derive(Debug, PartialEq, Eq)]
struct Successor {
    pid: u32,
    token: Option<u64>,
}

impl Successor {
    fn of(pid: u32) -> Self {
        Self {
            pid,
            token: crate::proc::inspector().start_token(pid),
        }
    }

    fn parse(saved: &str) -> Option<Self> {
        let mut words = saved.split_whitespace();
        Some(Self {
            pid: words.next()?.parse().ok()?,
            token: words.next().and_then(|token| token.parse().ok()),
        })
    }

    fn alive(&self) -> bool {
        ipc::process_alive(self.pid) && (self.token.is_none() || *self == Self::of(self.pid))
    }
}

impl std::fmt::Display for Successor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.pid)?;
        match self.token {
            Some(token) => write!(f, " {token}"),
            None => Ok(()),
        }
    }
}

/// Session locks stay beside the state they protect. A full or read-only state volume
/// must not prevent a replacement from starting with its saved frame settings.
static HANDOFFS: OnceLock<PathBuf> = OnceLock::new();

/// Use the server's private runtime directory if state cannot take a session handoff.
/// Set it before opening the startup marker or starting any workers.
pub fn session_handoffs(dirs: &Dirs) {
    let _ = HANDOFFS.set(dirs.runtime().to_owned());
}

fn reservation(dir: &Path, path: &Path) -> PathBuf {
    let key = xxhash_rust::xxh3::xxh3_64(path.as_os_str().as_encoded_bytes());
    dir.join(format!("session-{key:016x}.starting"))
}

/// An editor's reservation of a socket or session through a restart.
#[derive(Clone, Debug)]
pub struct Primary {
    lock: std::sync::Arc<ipc::LockFile>,
    successor: PathBuf,
    fallback: Option<PathBuf>,
}

impl Primary {
    /// File locks close on exec. Keep the [`Successor`] under the same lock so that a second
    /// launcher cannot intercept the start between spawn or exec and the new editor taking the lock.
    fn claim(dirs: &Dirs, pid: u32) -> io::Result<Option<Self>> {
        let dir = ipc::instance::socket_dir(dirs.runtime(), dirs.app());
        ipc::prepare_private_dir(&dir)?;
        Self::claim_at(&dir.join("default.owner"), pid, None)
    }

    fn claim_at(path: &Path, pid: u32, runtime: Option<&Path>) -> io::Result<Option<Self>> {
        let Some(lock) = ipc::try_lock(path)? else {
            return Ok(None);
        };
        // The state directory can be shared across desktop sessions with different runtimes.
        let successor = path.with_extension("starting");
        let fallback = runtime.map(|dir| reservation(dir, path));
        for file in fallback.iter().chain([&successor]) {
            match std::fs::read_to_string(file) {
                Ok(saved) => {
                    if Successor::parse(&saved).is_some_and(|next| next.pid != pid && next.alive()) {
                        return Ok(None);
                    }
                    std::fs::remove_file(file)?;
                    // The fallback is used precisely when the state path cannot be written.
                    break;
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
        Ok(Some(Self {
            lock: lock.into(),
            successor,
            fallback,
        }))
    }

    /// Take a session lock. Restarts and explicit checkpoints can wait for the previous writer.
    ///
    /// # Errors
    ///
    /// The lock or its reservation could not be read.
    pub fn session(path: &Path, wait: bool) -> io::Result<Option<Self>> {
        let deadline = Instant::now() + START_LIMIT;
        loop {
            let owner = Self::claim_at(path, std::process::id(), HANDOFFS.get().map(PathBuf::as_path))?;
            if owner.is_some() || !wait || Instant::now() >= deadline {
                return Ok(owner);
            }
            std::thread::sleep(POLL);
        }
    }

    /// Both writers use the same lock, even with different socket directories. If state
    /// is unwritable the owner can still restart with the frames it carries.
    ///
    /// # Errors
    ///
    /// Another editor holds the checkpoint or its lock cannot be opened.
    pub fn checkpoint(dirs: &Dirs) -> io::Result<Self> {
        let lock = dirs.state().join("checkpoint.lock");
        let fallback = reservation(dirs.runtime(), dirs.state()).with_extension("lock");
        // A state volume can become writable again before the replacement has read its session.
        let owner = if fallback.exists() {
            Self::session(&fallback, true)?
        } else {
            Self::session(&lock, true).or_else(|_| {
                ipc::prepare_private_dir(dirs.runtime())?;
                Self::session(&fallback, true)
            })?
        };
        let owner = owner.ok_or(io::ErrorKind::WouldBlock)?;
        // The replacement can remove this temporary lock between open and try_lock.
        if local::file_id(&owner.lock.file)? != local::path_id(&owner.successor.with_extension("lock"))? {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        Ok(owner)
    }

    /// The replacement has loaded the shared session. Remove the checkpoint lock while held.
    pub fn finish_checkpoint(dirs: &Dirs) {
        if let Ok(owner) = Self::checkpoint(dirs) {
            let _ = ops::remove_file(&owner.successor.with_extension("lock"));
        }
    }

    /// Reserve the primary for an editor, or wait for the editor that owns it to answer.
    /// Only a replacement can cross its predecessor's restart reservation.
    pub fn acquire(dirs: &Dirs, endpoint: &Endpoint) -> io::Result<Option<Self>> {
        let limit = other_start_limit();
        let deadline = Instant::now() + limit;
        loop {
            if let Some(owner) = Self::claim(dirs, std::process::id())? {
                // Recheck after acquiring ownership, including servers started without this guard.
                match ipc::probe(endpoint) {
                    Probe::Nobody => return Ok(Some(owner)),
                    Probe::Answers => return Ok(None),
                    // A server that takes no connections is still no reason to start another.
                    Probe::Busy => {}
                }
            } else if ipc::answers(endpoint) {
                return Ok(None);
            }
            wait_for_poll(endpoint, deadline, limit)?;
        }
    }

    /// Name the next process before releasing this process's lock.
    pub(crate) fn pass_to(self, pid: u32) -> io::Result<()> {
        let next = Successor::of(pid).to_string();
        let Err(err) = std::fs::write(&self.successor, &next) else {
            return Ok(());
        };
        let Some(fallback) = &self.fallback else {
            return Err(err);
        };
        // A Windows child can already be running. Even if neither volume can take
        // the reservation, let the replacement claim the lock and restore its frames.
        if let Some(dir) = fallback.parent()
            && let Err(err) = ipc::prepare_private_dir(dir).and_then(|()| std::fs::write(fallback, next))
        {
            tracing::warn!(target: "ned_platform", "cannot reserve session for restart: {err}");
        }
        Ok(())
    }
}

const LOG_LINES: usize = 20;

#[derive(Debug)]
pub enum StartError {
    Spawn(io::Error),
    NoAnswer {
        err: io::Error,
        log: Option<(PathBuf, String)>,
    },
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StartError::Spawn(err) => write!(f, "cannot start the server: {err}"),
            StartError::NoAnswer { err, log: None } => write!(f, "{err}"),
            StartError::NoAnswer {
                err,
                log: Some((log, tail)),
            } => {
                write!(f, "{err}; the end of {}:\n{tail}", log.display())
            }
        }
    }
}

impl std::error::Error for StartError {}

/// Returns `None` if another launcher or a restarting editor owns this start.
pub fn start_and_wait(
    gui: &Path,
    args: &[OsString],
    dirs: &Dirs,
    endpoint: &Endpoint,
) -> Result<Option<u32>, StartError> {
    let log = log_path(dirs);
    let Some(owner) = Primary::acquire(dirs, endpoint).map_err(StartError::Spawn)? else {
        return Ok(None);
    };
    let (child, logged) = start_detached(gui, args, &log, &[]).map_err(StartError::Spawn)?;
    owner.pass_to(child).map_err(StartError::Spawn)?;
    wait_until_answers(endpoint, start_limit(login::Launch::current())).map_err(|err| {
        StartError::NoAnswer {
            err,
            log: logged.then(|| {
                let tail = log_tail(&log, LOG_LINES);
                (log, tail)
            }),
        }
    })?;
    Ok(Some(child))
}

/// Linux appends ` (deleted)` to `/proc/self/exe` after a rebuild replaces the binary.
/// Restart from the original path if the new build is there.
pub fn own_program() -> io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    Ok(undeleted(exe, |path| path.is_file()))
}

fn undeleted(exe: PathBuf, exists: impl Fn(&Path) -> bool) -> PathBuf {
    match exe.to_str().and_then(|name| name.strip_suffix(" (deleted)")) {
        Some(path) if cfg!(target_os = "linux") && exists(Path::new(path)) => PathBuf::from(path),
        _ => exe,
    }
}

pub fn detached() -> bool {
    std::env::var_os(DETACHED_ENV).is_some_and(|v| v == "1")
}

const POLL: Duration = Duration::from_millis(20);

pub fn wait_until_answers(endpoint: &Endpoint, limit: Duration) -> io::Result<()> {
    let deadline = Instant::now() + limit;
    while !ipc::answers(endpoint) {
        wait_for_poll(endpoint, deadline, limit)?;
    }
    Ok(())
}

fn wait_for_poll(endpoint: &Endpoint, deadline: Instant, limit: Duration) -> io::Result<()> {
    if Instant::now() >= deadline {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "no server answered on {endpoint} within {} s",
                limit.as_secs_f32()
            ),
        ));
    }
    std::thread::sleep(POLL);
    Ok(())
}

pub fn log_tail(log: &Path, lines: usize) -> String {
    use std::io::{Read, Seek, SeekFrom};

    const TAIL: u64 = 64 << 10;
    let mut bytes = Vec::new();
    let read = std::fs::File::open(log).and_then(|mut file| {
        let start = file.metadata()?.len().saturating_sub(TAIL);
        file.seek(SeekFrom::Start(start))?;
        file.take(TAIL).read_to_end(&mut bytes)
    });
    if read.is_err() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut tail: Vec<_> = text.lines().rev().take(lines).collect();
    tail.reverse();
    tail.join("\n")
}

/// Starts `command`'s process in a session of its own, so its terminal's hang-up never reaches it.
#[cfg(unix)]
#[allow(
    unsafe_code,
    reason = "setsid(2) in the child before exec detaches the server"
)]
fn new_session(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: setsid(2) is async-signal-safe and touches no memory; it fails only in a process group
    // leader, which a freshly forked child is not.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
}

#[cfg(not(unix))]
fn new_session(_command: &mut Command) {}

/// The clipboard keeper needs its own scope to survive systemd killing the server's cgroup.
/// Keep `KillMode=control-group` so systemd still stops other jobs if the server crashes.
pub fn scoped(command: Command) -> Command {
    if std::env::var_os(INVOCATION_ID).is_none_or(|id| id.is_empty()) || !cfg!(target_os = "linux") {
        return command;
    }
    let mut scope = Command::new("systemd-run");
    scope
        .args(["--user", "--scope", "--quiet", "--collect", "--"])
        .arg(command.get_program())
        .args(command.get_args());
    for (key, value) in command.get_envs() {
        match value {
            Some(value) => scope.env(key, value),
            None => scope.env_remove(key),
        };
    }
    if let Some(dir) = command.get_current_dir() {
        scope.current_dir(dir);
    }
    scope
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Backend {
    Systemd,
    LaunchAgent,
    RunKey,
}

impl Backend {
    pub fn native() -> Option<Backend> {
        if cfg!(target_os = "linux") {
            Some(Backend::Systemd)
        } else if cfg!(target_os = "macos") {
            Some(Backend::LaunchAgent)
        } else if cfg!(windows) {
            Some(Backend::RunKey)
        } else {
            None
        }
    }

    /// On macOS, installing a new agent also starts it immediately.
    pub fn install(self, gui: &Path, dirs: &Dirs) -> io::Result<()> {
        refuse_in_tests()?;
        match self {
            Backend::Systemd => systemd::install(gui, dirs),
            Backend::LaunchAgent => macos::install(gui, &home()?),
            Backend::RunKey => windows::install(gui),
        }
    }

    /// Removal leaves a running server alone.
    pub fn remove(self) -> io::Result<()> {
        refuse_in_tests()?;
        match self {
            Backend::Systemd => systemd::remove(),
            Backend::LaunchAgent => macos::remove(&home()?),
            Backend::RunKey => windows::remove(),
        }
    }

    pub fn enabled(self) -> io::Result<bool> {
        match self {
            Backend::Systemd => systemd::enabled(),
            Backend::LaunchAgent => Ok(macos::enabled(&home()?)),
            Backend::RunKey => windows::enabled(),
        }
    }
}

/// `None` removes the login item.
pub fn set(gui: Option<&Path>, dirs: &Dirs) -> io::Result<()> {
    let backend = Backend::native()
        .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "this platform has no login item"))?;
    match gui {
        Some(gui) => backend.install(gui, dirs),
        None => backend.remove(),
    }
}

fn refuse_in_tests() -> io::Result<()> {
    if test_guard_armed() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the login item is never changed in tests",
        ));
    }
    Ok(())
}

fn home() -> io::Result<PathBuf> {
    crate::dirs::passwd_home().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no home directory"))
}

/// Returns whether the file changed.
fn replace_file(path: &Path, text: &str) -> io::Result<bool> {
    if std::fs::read(path).is_ok_and(|installed| installed == text.as_bytes()) {
        return Ok(false);
    }
    let (Some(dir), Some(_)) = (path.parent(), path.file_name()) else {
        return Err(io::Error::other(format!("{} names no file", path.display())));
    };
    ops::create_dir_all_mode(dir, 0o755)?;
    crate::fs::atomic::write_new_with_durability(
        path,
        text.as_bytes(),
        0o644,
        crate::fs::atomic::Durability::Synced,
    )?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unavailable_log_does_not_prevent_launch_and_a_bare_start_skips_it() {
        let dir = crate::test_tools::Scratch::with_prefix("log").unwrap();
        let missing = dir.join("missing");
        let err = start_detached(&missing, &[], &dir, &[]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound, "the executable was tried");
        let log = dir.join(LOG);
        let _ = start_detached(&missing, &["-Q".into(), FG_DAEMON.into()], &log, &[]);
        assert!(!log.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_login_timeout_leaves_time_to_start_the_server() {
        let launch = login::Launch::default();
        assert!(start_limit(launch) >= login::TIMEOUT + START_LIMIT);
        assert_eq!(other_start_limit(), START_LIMIT + login::TIMEOUT);
        assert_eq!(
            start_limit(login::Launch {
                terminal: true,
                ..launch
            }),
            START_LIMIT
        );
    }

    #[test]
    fn only_the_started_editor_can_claim_a_cold_start_or_restart() {
        let scratch = crate::test_tools::Scratch::with_prefix("p").expect("private root");
        let pid = std::process::id();
        let dirs = Dirs::under(&scratch, "p").expect("private directories");
        let contender = || Primary::claim(&dirs, pid + 1).expect("another launch");
        let launcher = contender().expect("the first launch");
        assert!(contender().is_none(), "no second launcher before spawn");
        launcher.pass_to(pid).expect("hand over to the child");
        assert!(contender().is_none(), "the listener has not started yet");
        let editor = Primary::claim(&dirs, pid).unwrap().expect("the child");
        assert!(contender().is_none(), "the listener stopped for recovery");
        editor.pass_to(pid).expect("hand over across exec");
        assert!(contender().is_none(), "only the replacement may start");
        let restored = Primary::claim(&dirs, pid).unwrap().expect("replacement");
        assert!(contender().is_none());
        restored.pass_to(u32::MAX).expect("a start that failed");
        let next = contender().expect("the successor is no longer alive");
        drop(next);
        assert!(contender().is_some(), "a normal exit releases ownership");

        let marker = scratch.join("startup.lock");
        let runtime = dirs.runtime();
        let claim = |who| Primary::claim_at(&marker, who, Some(runtime)).expect("session lock");
        let owner = claim(pid).expect("owner");
        std::fs::create_dir(marker.with_extension("starting")).expect("block state writes");
        owner.pass_to(pid).expect("handoff without writing state");
        assert!(claim(pid + 1).is_none(), "another start cannot claim the session");
        let replacement = claim(pid).expect("replacement");
        std::fs::create_dir(reservation(runtime, &marker)).expect("block the runtime reservation");
        replacement
            .pass_to(pid)
            .expect("a failed reservation cannot abort exec");

        dirs.create_private().expect("state directory");
        let checkpoint = Primary::checkpoint(&dirs).expect("restart checkpoint");
        let lock = dirs.state().join("checkpoint.lock");
        let guest = || Primary::claim_at(&lock, pid + 1, None).expect("guest checkpoint");
        assert!(guest().is_none(), "the owner is saving");
        checkpoint.pass_to(pid).expect("owner exits");
        assert!(guest().is_none(), "the replacement has yet to read the session");
        Primary::finish_checkpoint(&dirs);
        assert!(!lock.exists(), "the restart leaves no extra state");
        assert!(guest().is_some(), "the guest can save again");

        std::fs::remove_file(&lock).expect("guest released the lock");
        std::fs::create_dir(&lock).expect("block the state lock");
        let checkpoint = Primary::checkpoint(&dirs).expect("reserve in the runtime directory");
        std::fs::remove_dir(&lock).expect("state writable again");
        checkpoint.pass_to(pid).expect("hand over the runtime lock");
        Primary::finish_checkpoint(&dirs);
        let fallback = reservation(dirs.runtime(), dirs.state()).with_extension("lock");
        assert!(!fallback.exists(), "the replacement took the same lock");
    }

    #[test]
    fn tests_never_touch_the_login_item() {
        let dirs = Dirs::under(&std::env::temp_dir(), "ned-test-autostart").expect("dirs");
        let refused = set(Some(Path::new("/usr/bin/ned-editor")), &dirs).expect_err("refused");
        assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
        let refused = set(None, &dirs).expect_err("removal needs no executable");
        assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
        for backend in [Backend::Systemd, Backend::LaunchAgent, Backend::RunKey] {
            let refused = backend
                .install(Path::new("/usr/bin/ned-editor"), &dirs)
                .expect_err("refused");
            assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied, "{backend:?}");
            let refused = backend.remove().expect_err("refused");
            assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied, "{backend:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[allow(unsafe_code, reason = "listen(2) shortens the test socket's queue")]
    fn a_server_that_takes_no_connections_cannot_hang_a_start() {
        use std::os::fd::AsRawFd;
        let scratch = crate::test_tools::Scratch::with_prefix("q").expect("private root");
        let dirs = Dirs::under(&scratch, "q").expect("private directories");
        let dir = ipc::instance::socket_dir(dirs.runtime(), dirs.app());
        ipc::prepare_private_dir(&dir).expect("a directory");
        let endpoint = ipc::instance::endpoint(&dir, ipc::instance::PRIMARY);
        let listener = std::os::unix::net::UnixListener::bind(endpoint.as_path()).expect("bound");
        // SAFETY: listen(2) on a socket the test owns; it only shortens the queue.
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        let queued =
            std::os::unix::net::UnixStream::connect(endpoint.as_path()).expect("the queue's one place");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(Primary::acquire(&dirs, &endpoint).map(|owner| owner.is_some()));
        });
        let answer = rx
            .recv_timeout(other_start_limit() + Duration::from_secs(5))
            .expect("the start gives up at its limit");
        let err = answer.expect_err("no second server beside the busy one");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        drop(queued);
    }
}
