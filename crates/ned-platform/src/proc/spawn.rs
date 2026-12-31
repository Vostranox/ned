// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Spawn only on `ned-spawn` so the orphan reaper cannot run before registration.
//! Resolve programs using the child's `PATH` because libc would search ned's.
//! Linux and macOS use `posix_spawn` for pipe jobs because `fork` gets slower as ned's memory grows.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::registry::Registered;
use super::{Group, GroupSignal, Pid};

/// On Unix, a kill policy targets every process group in a session the child leads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Session {
    /// Windows needs a new process group to target `CTRL_BREAK_EVENT`.
    #[default]
    Group,
    /// PTY jobs need a new session. For Unix pipe jobs this removes the controlling
    /// terminal so `ssh` and `sudo` use `ned-askpass`.
    /// On Windows a hidden console can still read input, so Git normally runs without one.
    New,
    /// A Windows pipe job whose helpers can outlive a normal exit. Native programs run without a
    /// console. The command interpreter gets a hidden one for its children.
    #[cfg(windows)]
    Detached,
    /// A Windows pipe job with a private console for Git's cooperative interrupt.
    #[cfg(windows)]
    Git,
}

impl Session {
    /// A local commit may need `CTRL_C_EVENT` on Windows to release its index lock during a hook.
    pub fn git_commit() -> Self {
        #[cfg(windows)]
        return Self::Git;
        #[cfg(not(windows))]
        Self::Group
    }

    /// On Windows, detaches native Git and its helpers to avoid prompts on a hidden console,
    /// except when [`Session::git_commit`] requested a private console.
    #[must_use]
    pub fn for_git(self) -> Self {
        #[cfg(windows)]
        if self != Self::Git {
            return Self::Detached;
        }
        self
    }
}

#[derive(Clone)]
pub struct SpawnCommand {
    /// A path or a name looked up in the `PATH` of `env`. It is also the child's `argv[0]`, except
    /// for Windows batch files, which run through cmd.
    pub program: OsString,
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
    /// The environment, nothing inherited.
    pub env: Vec<(OsString, OsString)>,
    pub session: Session,
    /// On Windows, join arguments without C runtime quoting for programs like cmd that
    /// parse their own command line. Unix ignores this flag.
    pub raw_args: bool,
}

impl std::fmt::Debug for SpawnCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Environment values may be secrets, so only their number shows.
        f.debug_struct("SpawnCommand")
            .field("program", &self.program)
            .field("args", &self.args)
            .field("cwd", &self.cwd)
            .field("env_variables", &self.env.len())
            .field("session", &self.session)
            .field("raw_args", &self.raw_args)
            .finish()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Stderr {
    #[default]
    Null,
    Pipe,
    /// Into the standard output pipe (`2>&1`), so the two keep their order.
    IntoStdout,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct PipeSetup {
    pub stdin: bool,
    pub stdout: bool,
    pub stderr: Stderr,
    /// Windows console programs can use the console code page even when writing to a pipe.
    pub utf8_console: bool,
    /// On Windows, keep only the leader in the job so programs it launches can outlive ned.
    pub independent_children: bool,
}

/// Windows reports interrupts and job kills as exit codes. Use `was_interrupted` and `killed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProcessExit {
    Code(i32),
    Signal { signal: i32, core: bool },
}

/// `STATUS_CONTROL_C_EXIT` is the Windows console exit code for `CTRL_C_EVENT` or `CTRL_BREAK_EVENT`.
pub const CONTROL_C_EXIT: i32 = 0xC000_013A_u32.cast_signed();

/// Use the NTSTATUS customer bit to avoid system codes and end with SIGKILL's 9.
pub const JOB_KILLED_EXIT: i32 = 0xE000_0009_u32.cast_signed();

/// A Windows process can exit with `STATUS_DLL_INIT_FAILED` if `CTRL_BREAK_EVENT` reaches it while
/// it is loading its libraries.
const DLL_INIT_FAILED_EXIT: i32 = 0xC000_0142_u32.cast_signed();

impl ProcessExit {
    pub fn was_interrupted(self) -> bool {
        self.interrupted_where(imp::EXIT_CODES_TELL)
    }

    fn interrupted_where(self, codes_tell: bool) -> bool {
        match self {
            ProcessExit::Signal { signal, .. } => signal == libc::SIGINT,
            ProcessExit::Code(code) => codes_tell && code == CONTROL_C_EXIT,
        }
    }

    /// Only count `STATUS_DLL_INIT_FAILED` as an interrupt if one was sent.
    pub fn interrupted_while_starting(self) -> bool {
        imp::EXIT_CODES_TELL && self == ProcessExit::Code(DLL_INIT_FAILED_EXIT)
    }

    pub fn core_dumped(self) -> bool {
        matches!(self, ProcessExit::Signal { core: true, .. })
    }

    pub fn killed(self) -> bool {
        self.killed_where(imp::EXIT_CODES_TELL)
    }

    fn killed_where(self, codes_tell: bool) -> bool {
        match self {
            ProcessExit::Signal { .. } => true,
            ProcessExit::Code(code) => codes_tell && (code == CONTROL_C_EXIT || code == JOB_KILLED_EXIT),
        }
    }
}

#[derive(Debug)]
pub struct ChildIo(pub(crate) imp::Io);

/// Dropping an unreaped child kills its group and requests a reaper scan unless disowned.
#[derive(Debug)]
pub struct Child {
    pid: Pid,
    waiter: imp::Waiter,
    io: Option<ChildIo>,
    registered: Option<Registered>,
    exit: Option<ProcessExit>,
    /// The drive letter it started on (cmd in a network folder, Windows), held until it exits.
    share: Option<super::share_drive::Lease>,
    disowned: bool,
}

impl Child {
    pub(crate) fn new(waiter: imp::Waiter, io: ChildIo, registered: Registered) -> Child {
        Child {
            pid: waiter.pid(),
            waiter,
            io: Some(io),
            registered: Some(registered),
            exit: None,
            share: None,
            disowned: false,
        }
    }

    pub(crate) fn hold_share(&mut self, lease: super::share_drive::Lease) {
        self.share = Some(lease);
    }

    /// On Unix the PID also identifies the child's process group and any session it leads.
    pub fn pid(&self) -> Pid {
        self.pid
    }

    pub fn group(&self) -> Group {
        Group::of_child(self.pid)
    }

    /// Leave the child running. The reaper collects its status on Linux, `ned-spawn` on other Unixes.
    pub(crate) fn disown(mut self) {
        self.registered = None;
        self.io = None;
        self.disowned = true;
        super::spawner::poke_reaper();
        #[cfg(all(unix, not(target_os = "linux")))]
        super::spawner::wait_abandoned(self.waiter.pid());
    }

    pub fn take_io(&mut self) -> Option<ChildIo> {
        self.io.take()
    }

    /// Cancellation is safe and later waits return the same status. Unix requires a Tokio runtime
    /// with I/O and signal drivers.
    pub async fn wait(&mut self) -> io::Result<ProcessExit> {
        if let Some(exit) = self.exit {
            return Ok(exit);
        }
        let exit = self.waiter.wait().await?;
        self.exit = Some(exit);
        // Once reaped, the child's pid can be reused.
        self.registered = None;
        self.share = None;
        Ok(exit)
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        if self.exit.is_some() || self.disowned {
            return;
        }
        // Unregistered first: once the kill lands, the reaper must be free to take the zombie.
        self.registered = None;
        let _ = self.group().signal(GroupSignal::Kill);
        // A child that had already exited sends no new SIGCHLD.
        super::spawner::poke_reaper();
        #[cfg(all(unix, not(target_os = "linux")))]
        super::spawner::wait_abandoned(self.waiter.pid());
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
pub(super) async fn wait_abandoned(pid: Pid) {
    let _ = imp::Waiter::new(pid).wait().await;
}

pub(crate) fn spawn_pipes(cmd: &SpawnCommand, resolved: &Resolved, setup: PipeSetup) -> io::Result<Child> {
    imp::spawn_pipes(cmd, resolved, setup)
}

pub(super) fn is_batch(program: &Path) -> bool {
    program
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("cmd"))
}

#[derive(Debug)]
pub(crate) struct Resolved {
    pub(crate) program: PathBuf,
    /// The absolute working directory, resolved against [`crate::dirs::launch_dir`] if relative.
    /// The lookup and the child's `chdir` use this one path, so the child runs the program that was found.
    pub(crate) cwd: PathBuf,
}

#[cfg(all(test, windows))]
thread_local! {
    pub(super) static RESOLUTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) fn resolve(cmd: &SpawnCommand) -> io::Result<Resolved> {
    #[cfg(all(test, windows))]
    RESOLUTIONS.set(RESOLUTIONS.get() + 1);
    let cwd = if cmd.cwd.is_absolute() {
        cmd.cwd.clone()
    } else {
        crate::dirs::launch_dir()?.join(&cmd.cwd)
    };
    if !cwd.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no directory {}", cmd.cwd.display()),
        ));
    }
    let cwd = std::path::absolute(cwd)?;
    let path = crate::env::var(&cmd.env, "PATH");
    let program = find_program(&cmd.program, path, &cwd)?;
    Ok(Resolved { program, cwd })
}

fn default_path() -> OsString {
    if cfg!(windows) {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| OsString::from(r"C:\Windows"));
        let mut path = root.clone();
        path.push(r"\System32;");
        path.push(root);
        path
    } else {
        OsString::from("/usr/local/bin:/usr/bin:/bin")
    }
}

/// Skip empty `PATH` entries. The working directory may be untrusted and a trailing `;` is
/// common on Windows. Use `PATHEXT` there to find batch files that `CreateProcessW` misses.
/// This lookup performs blocking filesystem checks.
pub fn find_program(program: &OsStr, path: Option<&OsStr>, cwd: &Path) -> io::Result<PathBuf> {
    let home = crate::dirs::home();
    find_with_home(program, path, cwd, home.as_deref())
}

/// Conservatively counts empty `PATH` entries even though lookup skips them.
pub fn depends_on_cwd(program: &OsStr, path: Option<&OsStr>) -> bool {
    if imp::is_path(program) {
        return !Path::new(program).is_absolute();
    }
    path.is_some_and(|path| std::env::split_paths(path).any(|dir| !dir.is_absolute()))
}

fn find_with_home(
    program: &OsStr,
    path: Option<&OsStr>,
    cwd: &Path,
    home: Option<&Path>,
) -> io::Result<PathBuf> {
    if program.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "no program"));
    }
    let name = Path::new(program);
    if let Some(home) = home.filter(|home| home.is_absolute())
        && name.starts_with("~")
        && name != Path::new("~")
    {
        return named(&crate::path::expand_tilde_in(
            name,
            Some(home),
            crate::path::Style::HOST,
        ));
    }
    if imp::is_path(program) {
        return named(&cwd.join(program));
    }
    let default;
    let path = match path {
        Some(path) => path,
        None => {
            default = default_path();
            &default
        }
    };
    let mut denied = false;
    for dir in std::env::split_paths(path).filter(|dir| !dir.as_os_str().is_empty()) {
        match lookup(&cwd.join(dir).join(program)) {
            Some(Ok(found)) => return Ok(found),
            Some(Err(())) => denied = true,
            None => {}
        }
    }
    if !denied && let Some(found) = system_stand_in(program) {
        return Ok(found);
    }
    Err(if denied {
        io::Error::new(io::ErrorKind::PermissionDenied, "not executable")
    } else {
        io::Error::new(io::ErrorKind::NotFound, "no such program")
    })
}

/// Windows ships libarchive's bsdtar as `System32\tar.exe`. Prefer an explicit `bsdtar` on PATH.
fn system_stand_in(program: &OsStr) -> Option<PathBuf> {
    if !cfg!(windows) || !program.eq_ignore_ascii_case("bsdtar") {
        return None;
    }
    let tar = Path::new(&std::env::var_os("SystemRoot")?)
        .join("System32")
        .join("tar.exe");
    tar.is_file().then_some(tar)
}

fn named(candidate: &Path) -> io::Result<PathBuf> {
    match lookup(candidate) {
        Some(Ok(found)) => Ok(found),
        Some(Err(())) => Err(io::Error::new(io::ErrorKind::PermissionDenied, "not executable")),
        None => Err(io::Error::new(io::ErrorKind::NotFound, "no such program")),
    }
}

/// `None` means absent, `Err` means present but not executable.
fn lookup(candidate: &Path) -> Option<Result<PathBuf, ()>> {
    let mut denied = false;
    for candidate in imp::candidates(candidate) {
        match executable(&candidate) {
            Some(true) => return Some(Ok(candidate)),
            Some(false) => denied = true,
            None => {}
        }
    }
    denied.then_some(Err(()))
}

fn executable(candidate: &Path) -> Option<bool> {
    let meta = std::fs::metadata(candidate)
        .ok()
        .filter(std::fs::Metadata::is_file)?;
    Some(imp::is_executable(candidate, &meta))
}

/// Close windows, stores and sockets first. Pass socket and session reservations to the successor
/// before another launch can claim them. On Windows, repeated restarts report each successor
/// to the same waiter so the client gets the last editor's exit code.
pub fn replace_process(
    mut cmd: Command,
    owners: impl IntoIterator<Item = crate::autostart::Primary>,
) -> io::Error {
    crate::env::for_child_command(&mut cmd);
    imp::replace_process(cmd, |pid| {
        owners.into_iter().try_for_each(|owner| owner.pass_to(pid))
    })
}

/// The Windows client needs the editor's exit code across restarts.
pub const CLIENT_WAITS_ENV: &str = "NED_CLIENT_WAITS";

/// Inherited pipe handle for reporting the successor to the Windows waiter.
pub const RESTART_WAITER_ENV: &str = "NED_RESTART_WAITER";

/// Keep the editor's restart role out of the environment passed to jobs.
pub const RESTART_VARIABLES: [&str; 2] = [CLIENT_WAITS_ENV, RESTART_WAITER_ENV];

/// Run before starting any children. Only a replacement may inherit the waiter pipe.
pub fn adopt_restart_role() {
    #[cfg(windows)]
    let _ = super::windows::restart_waiter();
}

#[cfg(unix)]
#[allow(
    unsafe_code,
    reason = "pidfd_open(2), waitpid(2); elsewhere sigaction(2) and signal(2) in pre_exec, and unwrapping \
              process-wrap's child"
)]
pub(crate) mod imp {
    use std::io;
    use std::os::fd::OwnedFd;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    use tokio::io::Interest;
    use tokio::io::unix::AsyncFd;

    use super::super::Pid;
    use super::ProcessExit;

    pub(super) const EXIT_CODES_TELL: bool = false;

    #[derive(Debug)]
    pub(crate) enum Io {
        Pipes {
            stdin: Option<OwnedFd>,
            stdout: Option<OwnedFd>,
            stderr: Option<OwnedFd>,
        },
        Pty {
            master: OwnedFd,
        },
    }

    pub(super) fn is_executable(_path: &std::path::Path, meta: &std::fs::Metadata) -> bool {
        meta.permissions().mode() & 0o111 != 0
    }

    pub(super) fn is_path(program: &std::ffi::OsStr) -> bool {
        program.as_encoded_bytes().contains(&b'/')
    }

    pub(super) fn candidates(candidate: &std::path::Path) -> impl Iterator<Item = std::path::PathBuf> {
        std::iter::once(candidate.to_path_buf())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) use self::posix::spawn_pipes;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub(super) use self::wrapped::spawn_pipes;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    mod posix {
        use std::io::{self, PipeReader, PipeWriter};
        use std::os::fd::{AsRawFd, OwnedFd};

        use super::super::super::posix_spawn::PosixSpawn;
        use super::super::super::registry::Registered;
        use super::super::{Child, ChildIo, PipeSetup, Resolved, SpawnCommand, Stderr};
        use super::{Io, Waiter};

        const NULL: &std::ffi::CStr = c"/dev/null";

        pub(in super::super) fn spawn_pipes(
            cmd: &SpawnCommand,
            resolved: &Resolved,
            setup: PipeSetup,
        ) -> io::Result<Child> {
            let mut spawn = PosixSpawn::new(resolved, cmd, cmd.session)?;
            let stdin = if setup.stdin {
                Some(pipe_into(&mut spawn, 0, |(read, _)| read.as_raw_fd())?)
            } else {
                spawn.open(0, NULL, libc::O_RDONLY)?;
                None
            };
            let stdout = if setup.stdout {
                Some(pipe_into(&mut spawn, 1, |(_, write)| write.as_raw_fd())?)
            } else {
                spawn.open(1, NULL, libc::O_WRONLY)?;
                None
            };
            let stderr = match (setup.stderr, &stdout) {
                (Stderr::Pipe, _) => Some(pipe_into(&mut spawn, 2, |(_, write)| write.as_raw_fd())?),
                (Stderr::IntoStdout, Some((_, write))) => {
                    spawn.dup2(write.as_raw_fd(), 2)?;
                    None
                }
                (Stderr::IntoStdout, None) | (Stderr::Null, _) => {
                    spawn.open(2, NULL, libc::O_WRONLY)?;
                    None
                }
            };
            let pid = spawn.spawn()?;
            let registered = Registered::insert(pid);
            let io = Io::Pipes {
                stdin: stdin.map(|(_, write)| OwnedFd::from(write)),
                stdout: stdout.map(|(read, _)| OwnedFd::from(read)),
                stderr: stderr.map(|(read, _)| OwnedFd::from(read)),
            };
            Ok(Child::new(Waiter::new(pid), ChildIo(io), registered))
        }

        /// Keep both ends alive until spawn runs the queued `dup2`.
        fn pipe_into(
            spawn: &mut PosixSpawn,
            fd: libc::c_int,
            child_end: impl Fn(&(PipeReader, PipeWriter)) -> libc::c_int,
        ) -> io::Result<(PipeReader, PipeWriter)> {
            let pipe = std::io::pipe()?;
            spawn.dup2(child_end(&pipe), fd)?;
            Ok(pipe)
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    mod wrapped {
        use std::io;
        use std::os::fd::OwnedFd;
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};

        use process_wrap::std::{CommandWrap, ProcessGroup, ProcessSession};

        use super::super::super::registry::Registered;
        use super::super::{Child, ChildIo, PipeSetup, Resolved, Session, SpawnCommand, Stderr};
        use super::{Io, Waiter};

        pub(in super::super) fn spawn_pipes(
            cmd: &SpawnCommand,
            resolved: &Resolved,
            setup: PipeSetup,
        ) -> io::Result<Child> {
            let mut command = Command::new(&resolved.program);
            command
                .arg0(&cmd.program)
                .args(&cmd.args)
                .current_dir(&resolved.cwd)
                .env_clear()
                .envs(cmd.env.iter().map(|(name, value)| (name, value)))
                .stdin(if setup.stdin {
                    Stdio::piped()
                } else {
                    Stdio::null()
                });
            reset_ignored_signals(&mut command);
            let merged = route_outputs(&mut command, setup)?;
            let mut wrapped = CommandWrap::from(command);
            match cmd.session {
                Session::Group => wrapped.wrap(ProcessGroup::leader()),
                Session::New => wrapped.wrap(ProcessSession),
            };
            let spawned = wrapped.spawn()?;
            // Release the parent's copies of the merged write end so the reader can see EOF.
            drop(wrapped);
            // SAFETY: the process-group wrappers add reaping the whole group to `wait` and nothing to `Drop`;
            // ned reaps the leader itself and leaves the rest to the orphan reaper, so taking the plain child out
            // breaks no invariant of theirs.
            let mut child = unsafe { spawned.try_into_inner_child() }
                .map_err(|_| io::Error::other("process-wrap returned a child of its own making"))?;
            let pid = child.id();
            let registered = Registered::insert(pid);
            let io = Io::Pipes {
                stdin: child.stdin.take().map(OwnedFd::from),
                stdout: merged.or_else(|| child.stdout.take().map(OwnedFd::from)),
                stderr: child.stderr.take().map(OwnedFd::from),
            };
            // The standard library's handle neither kills nor reaps when dropped: the waiter reaps by pid.
            drop(child);
            Ok(Child::new(Waiter::new(pid), ChildIo(io), registered))
        }

        /// A shell cannot trap signals it inherits as ignored. std already resets `SIGPIPE`.
        /// Only install `pre_exec` for other ignored signals because it forces a fork.
        fn reset_ignored_signals(command: &mut Command) {
            let ignored = ignored_signals();
            if ignored.is_empty() {
                return;
            }
            // SAFETY: the closure runs in the child between fork and exec; it only reads the vector the parent
            // filled and calls signal(2), which is async-signal-safe.
            unsafe {
                command.pre_exec(move || {
                    for &signal in &ignored {
                        libc::signal(signal, libc::SIG_DFL);
                    }
                    Ok(())
                });
            }
        }

        fn ignored_signals() -> Vec<libc::c_int> {
            (1..32)
                .filter(|signal| ![libc::SIGPIPE, libc::SIGKILL, libc::SIGSTOP].contains(signal))
                .filter(|&signal| {
                    let mut action = std::mem::MaybeUninit::<libc::sigaction>::uninit();
                    // SAFETY: sigaction(2) without a new action only fills `action`, which is read only when the
                    // call succeeded.
                    unsafe {
                        libc::sigaction(signal, std::ptr::null(), action.as_mut_ptr()) == 0
                            && action.assume_init().sa_sigaction == libc::SIG_IGN
                    }
                })
                .collect()
        }

        fn route_outputs(command: &mut Command, setup: PipeSetup) -> io::Result<Option<OwnedFd>> {
            let stdout = if setup.stdout {
                Stdio::piped()
            } else {
                Stdio::null()
            };
            match (setup.stdout, setup.stderr) {
                (true, Stderr::IntoStdout) => {
                    let (reader, writer) = std::io::pipe()?;
                    command.stdout(writer.try_clone()?).stderr(writer);
                    Ok(Some(OwnedFd::from(reader)))
                }
                (false, Stderr::IntoStdout) | (_, Stderr::Null) => {
                    command.stdout(stdout).stderr(Stdio::null());
                    Ok(None)
                }
                (_, Stderr::Pipe) => {
                    command.stdout(stdout).stderr(Stdio::piped());
                    Ok(None)
                }
            }
        }
    }

    #[derive(Debug)]
    pub(crate) struct Waiter {
        pid: Pid,
        exit: ExitSource,
    }

    #[derive(Debug)]
    enum ExitSource {
        /// The child's pidfd (Linux 5.3+), registered with the runtime on the first wait.
        Pidfd(Option<OwnedFd>, Option<AsyncFd<OwnedFd>>),
        Sigchld(Option<tokio::signal::unix::Signal>),
    }

    impl Waiter {
        pub(crate) fn new(pid: Pid) -> Waiter {
            let exit = match pidfd_open(pid) {
                Some(pidfd) => ExitSource::Pidfd(Some(pidfd), None),
                None => ExitSource::Sigchld(None),
            };
            Waiter { pid, exit }
        }

        pub(super) fn pid(&self) -> Pid {
            self.pid
        }

        pub(super) async fn wait(&mut self) -> io::Result<ProcessExit> {
            loop {
                if let Some(exit) = try_wait(self.pid)? {
                    return Ok(exit);
                }
                self.exit.next().await?;
            }
        }
    }

    fn try_wait(pid: Pid) -> io::Result<Option<ProcessExit>> {
        let pid = libc::pid_t::try_from(pid).map_err(io::Error::other)?;
        let mut status = 0;
        // SAFETY: waitpid(2) on one child with WNOHANG never blocks; `status` is valid for writes.
        let reaped = unsafe { libc::waitpid(pid, &raw mut status, libc::WNOHANG) };
        if reaped < 0 {
            let err = io::Error::last_os_error();
            return match err.kind() {
                io::ErrorKind::Interrupted => Ok(None),
                _ => Err(err),
            };
        }
        if reaped == 0 {
            return Ok(None);
        }
        Ok(Some(if libc::WIFSIGNALED(status) {
            ProcessExit::Signal {
                signal: libc::WTERMSIG(status),
                core: libc::WCOREDUMP(status),
            }
        } else {
            ProcessExit::Code(libc::WEXITSTATUS(status))
        }))
    }

    impl ExitSource {
        /// Register before rechecking the child so an exit in between cannot be missed.
        async fn next(&mut self) -> io::Result<()> {
            // Registering with a runtime's drivers would panic without one.
            if tokio::runtime::Handle::try_current().is_err() {
                return Err(io::Error::other("no tokio runtime is current"));
            }
            match self {
                ExitSource::Pidfd(pidfd, ready) => {
                    if let Some(pidfd) = pidfd.take() {
                        // SAFETY: the `OwnedFd` keeps the pidfd open, unchanged, while the `AsyncFd` owns it.
                        let registered =
                            unsafe { AsyncFd::register_with_interest(pidfd, Interest::READABLE) }?;
                        *ready = Some(registered);
                        return Ok(());
                    }
                    let ready = ready
                        .as_ref()
                        .ok_or_else(|| io::Error::other("the pidfd could not be registered"))?;
                    // Clear readiness in case the wake-up was spurious.
                    ready.readable().await?.clear_ready();
                    Ok(())
                }
                ExitSource::Sigchld(stream) => match stream {
                    None => {
                        *stream = Some(tokio::signal::unix::signal(
                            tokio::signal::unix::SignalKind::child(),
                        )?);
                        Ok(())
                    }
                    Some(stream) => match stream.recv().await {
                        Some(()) => Ok(()),
                        None => Err(io::Error::other("the runtime is shutting down")),
                    },
                },
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn pidfd_open(pid: u32) -> Option<OwnedFd> {
        use std::os::fd::FromRawFd;

        // SAFETY: pidfd_open(2) takes a pid and flags and returns a new descriptor or -1; the pid is our
        // unreaped child, so it cannot name another process.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, libc::pid_t::try_from(pid).ok()?, 0) };
        let fd = i32::try_from(fd).ok().filter(|fd| *fd >= 0)?;
        // SAFETY: the kernel just returned this descriptor, and nothing else owns it.
        Some(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    #[cfg(not(target_os = "linux"))]
    fn pidfd_open(_pid: u32) -> Option<OwnedFd> {
        None
    }

    pub(super) fn replace_process(
        mut cmd: Command,
        pass_to: impl FnOnce(u32) -> io::Result<()>,
    ) -> io::Error {
        // exec keeps our PID, so reservations and signals still reach the replacement.
        if let Err(err) = pass_to(std::process::id()) {
            return err;
        }
        cmd.exec()
    }
}

#[cfg(windows)]
#[allow(
    unsafe_code,
    reason = "RegisterWaitForSingleObject and UnregisterWaitEx with a context ned owns"
)]
pub(crate) mod imp {
    use std::ffi::{OsStr, c_void};
    use std::io;
    use std::os::windows::io::{AsRawHandle, OwnedHandle};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::Arc;

    use tokio::sync::Notify;
    use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Threading::{
        INFINITE, RegisterWaitForSingleObject, UnregisterWaitEx, WT_EXECUTEINWAITTHREAD, WT_EXECUTEONLYONCE,
    };

    use super::super::Pid;
    use super::super::registry::Registered;
    use super::super::windows::{self as win, Console, Job, PseudoConsole, Stdio};
    use super::{Child, ChildIo, PipeSetup, ProcessExit, Resolved, Session, SpawnCommand, Stderr};

    pub(super) const EXIT_CODES_TELL: bool = true;

    #[derive(Debug)]
    pub(crate) enum Io {
        Pipes {
            stdin: Option<OwnedHandle>,
            stdout: Option<OwnedHandle>,
            stderr: Option<OwnedHandle>,
        },
        Pty {
            console: PseudoConsole,
            input: OwnedHandle,
            output: OwnedHandle,
        },
    }

    pub(super) fn is_executable(path: &Path, _meta: &std::fs::Metadata) -> bool {
        let Some(ext) = path.extension().and_then(OsStr::to_str) else {
            return false;
        };
        path_extensions()
            .iter()
            .any(|known| known.trim_start_matches('.').eq_ignore_ascii_case(ext))
    }

    pub(super) fn is_path(program: &OsStr) -> bool {
        let bytes = program.as_encoded_bytes();
        bytes.contains(&b'/') || bytes.contains(&b'\\') || bytes.get(1) == Some(&b':')
    }

    pub(super) fn candidates(candidate: &Path) -> impl Iterator<Item = PathBuf> {
        let as_is = candidate.extension().is_some().then(|| candidate.to_path_buf());
        let base = candidate.as_os_str().to_owned();
        as_is
            .into_iter()
            .chain(path_extensions().into_iter().map(move |ext| {
                let mut with = base.clone();
                // Match common filenames like `git.exe` even when `PATHEXT` uses uppercase.
                with.push(ext.to_ascii_lowercase());
                PathBuf::from(with)
            }))
    }

    fn path_extensions() -> Vec<String> {
        let known = std::env::var("PATHEXT")
            .ok()
            .filter(|known| !known.trim().is_empty());
        known
            .as_deref()
            .unwrap_or(win::DEFAULT_PATHEXT)
            .split(';')
            .map(str::trim)
            .filter(|ext| ext.len() > 1 && ext.starts_with('.'))
            .map(str::to_owned)
            .collect()
    }

    pub(super) fn spawn_pipes(
        cmd: &SpawnCommand,
        resolved: &Resolved,
        setup: PipeSetup,
    ) -> io::Result<Child> {
        // A concurrent interrupt temporarily borrows another job's console. Keep selection,
        // any holder attachment, and CreateProcess in the same critical section.
        let _attached = win::ATTACHED.lock();
        let console = if cmd.session == Session::Detached {
            Console::Detached
        } else if cmd.session == Session::Git {
            Console::Git
        } else if cmd.session == Session::Group && win::has_console() {
            Console::Shared
        } else {
            Console::Hidden
        };
        let null = win::open_null()?;
        let (stdin, child_stdin) = if setup.stdin {
            let (read, write) = std::io::pipe()?;
            (Some(OwnedHandle::from(write)), Some(OwnedHandle::from(read)))
        } else {
            (None, None)
        };
        let (stdout, child_stdout) = if setup.stdout {
            let (read, write) = std::io::pipe()?;
            (Some(OwnedHandle::from(read)), Some(OwnedHandle::from(write)))
        } else {
            (None, None)
        };
        let (stderr, child_stderr) = if setup.stderr == Stderr::Pipe {
            let (read, write) = std::io::pipe()?;
            (Some(OwnedHandle::from(read)), Some(OwnedHandle::from(write)))
        } else {
            (None, None)
        };
        let raw = |end: &Option<OwnedHandle>| {
            end.as_ref()
                .map_or(null.as_raw_handle(), AsRawHandle::as_raw_handle)
        };
        let error = match setup.stderr {
            Stderr::Pipe => raw(&child_stderr),
            Stderr::IntoStdout => raw(&child_stdout),
            Stderr::Null => null.as_raw_handle(),
        };
        let stdio = Stdio::Handles([raw(&child_stdin), raw(&child_stdout), error]);
        let job = win::start(cmd, resolved, &stdio, console, setup)?;
        drop((child_stdin, child_stdout, child_stderr, null));
        let registered = Registered::insert(job.pid());
        let io = Io::Pipes {
            stdin,
            stdout,
            stderr,
        };
        Ok(Child::new(Waiter::new(job), ChildIo(io), registered))
    }

    /// Keep the registration and wake-up across cancelled waits.
    #[derive(Debug)]
    pub(crate) struct Waiter {
        registration: Option<Registration>,
        job: Arc<Job>,
    }

    #[derive(Debug)]
    struct Registration {
        wait: usize,
        /// The callback notifies this through a raw pointer. The registration keeps it alive until
        /// the wait is unregistered and the callback has returned.
        exited: Arc<Notify>,
        /// Keep the leader handle open through UnregisterWaitEx, even when the waiter is cancelled.
        _job: Arc<Job>,
    }

    unsafe extern "system" fn on_exit(context: *mut c_void, _timed_out: bool) {
        // SAFETY: the context is the `Notify` the registration keeps alive until its wait was unregistered
        // and every callback returned.
        unsafe { (*context.cast::<Notify>()).notify_one() };
    }

    impl Registration {
        fn new(job: &Arc<Job>) -> io::Result<Registration> {
            let exited = Arc::new(Notify::new());
            let mut wait: HANDLE = std::ptr::null_mut();
            // SAFETY: the process handle is open while the job lives, which outlives the registration; the
            // context stays valid until `drop` unregistered the wait and waited for its callback.
            let ok = unsafe {
                RegisterWaitForSingleObject(
                    &raw mut wait,
                    job.leader(),
                    Some(on_exit),
                    Arc::as_ptr(&exited).cast(),
                    INFINITE,
                    WT_EXECUTEONLYONCE | WT_EXECUTEINWAITTHREAD,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Registration {
                wait: wait as usize,
                exited,
                _job: Arc::clone(job),
            })
        }
    }

    impl Drop for Registration {
        fn drop(&mut self) {
            // SAFETY: the wait was registered by `new` and is unregistered once; INVALID_HANDLE_VALUE waits
            // for a running callback, so the context outlives it.
            unsafe { UnregisterWaitEx(self.wait as HANDLE, INVALID_HANDLE_VALUE) };
        }
    }

    impl Waiter {
        pub(crate) fn new(job: Arc<Job>) -> Waiter {
            Waiter {
                registration: None,
                job,
            }
        }

        pub(super) fn pid(&self) -> Pid {
            self.job.pid()
        }

        pub(super) async fn wait(&mut self) -> io::Result<ProcessExit> {
            loop {
                if let Some(code) = self.job.exit_code()? {
                    self.registration = None;
                    return Ok(ProcessExit::Code(code.cast_signed()));
                }
                match &self.registration {
                    // Registered before the next look, so an exit in between is not missed.
                    None => self.registration = Some(Registration::new(&self.job)?),
                    Some(registration) => registration.exited.notified().await,
                }
            }
        }
    }

    #[test]
    fn a_pending_wait_keeps_the_leader_handle_open_until_unregistered() {
        let mut waiter = Waiter::new(win::idle_job());
        let job = Arc::downgrade(&waiter.job);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(std::pin::pin!(waiter.wait()).as_mut().poll(&mut cx).is_pending());
        let pending = waiter.registration.take().unwrap();
        drop(waiter);
        assert!(job.upgrade().is_some(), "the wait still needs the leader handle");
        drop(pending);
        assert!(job.upgrade().is_none());
    }

    pub(super) fn replace_process(
        mut cmd: Command,
        pass_to: impl FnOnce(u32) -> io::Result<()>,
    ) -> io::Error {
        win::destroy_closed_windows();
        for name in super::RESTART_VARIABLES {
            cmd.env_remove(name);
        }
        // Windows has no exec. Only the first editor with a waiting client needs to stay alive.
        let mut waiting = None;
        let started = if let Some(waiter) = win::restart_waiter() {
            win::relay(cmd, waiter)
        } else if std::env::var_os(super::CLIENT_WAITS_ENV).is_none()
            && std::env::var_os(super::RESTART_WAITER_ENV).is_none()
        {
            win::hand_over(cmd)
        } else {
            win::start_replacement(cmd).map(|replacement| {
                let pid = replacement.child.id();
                waiting = Some(replacement);
                pid
            })
        };
        let pid = match started {
            Ok(pid) => pid,
            Err(err) => return err,
        };
        if let Err(err) = pass_to(pid) {
            return err;
        }
        let Some(replacement) = waiting else {
            std::process::exit(0);
        };
        win::leave_interrupts_to_replacement();
        std::process::exit(win::wait_for_replacements(replacement))
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use crate::pty::open::{PtyUse, spawn_pty};

    fn scratch(name: &str) -> crate::test_tools::Scratch {
        crate::test_tools::Scratch::new(&format!("spawn-{name}")).expect("the scratch directory is created")
    }

    #[test]
    fn an_empty_path_entry_names_no_directory() {
        let dir = scratch("empty-entry");
        crate::test_tools::write_tool(&dir, "ned-test-tool", "#!/bin/sh\n");
        let find =
            |program: &str, path: &str| find_program(OsStr::new(program), Some(OsStr::new(path)), &dir);
        for path in ["", ":", "/nowhere:", ":/nowhere", "/nowhere::/nowhere"] {
            let found = find("ned-test-tool", path);
            assert_eq!(
                found.expect_err("not on that PATH").kind(),
                io::ErrorKind::NotFound,
                "{path:?}"
            );
        }
        let tool = dir.join("ned-test-tool");
        assert_eq!(find("./ned-test-tool", "").expect("a path"), tool);
        assert_eq!(find("ned-test-tool", "/nowhere:.").expect("PATH names `.`"), tool);
    }

    fn relative_to_here(dir: &Path) -> PathBuf {
        let here = std::env::current_dir().expect("a working directory");
        let up = here.components().count() - 1;
        let mut relative: PathBuf = std::iter::repeat_n("..", up).collect();
        relative.push(dir.strip_prefix("/").expect("an absolute directory"));
        relative
    }

    #[test]
    fn a_relative_directory_is_neds_and_the_child_runs_the_program_found_there() {
        use std::io::Read;

        let dir = scratch("relative");
        crate::test_tools::write_tool(&dir, "run.sh", "#!/bin/sh\npwd -P\n");
        let cmd = SpawnCommand {
            program: "./run.sh".into(),
            args: Vec::new(),
            cwd: relative_to_here(&dir),
            env: vec![("PATH".into(), "/usr/bin:/bin".into())],
            session: Session::Group,
            raw_args: false,
        };
        assert!(cmd.cwd.is_relative(), "{}", cmd.cwd.display());
        let resolved = resolve(&cmd).expect("found");
        assert!(
            resolved.cwd.is_absolute() && resolved.program.is_absolute(),
            "{resolved:?}"
        );
        let setup = PipeSetup {
            stdin: false,
            stdout: true,
            stderr: Stderr::Null,
            ..PipeSetup::default()
        };
        let mut child = spawn_pipes(&cmd, &resolved, setup).expect("the program runs");
        let imp::Io::Pipes { stdout, .. } = child.take_io().expect("its descriptors").0 else {
            panic!("pipes");
        };
        let mut output = String::new();
        std::fs::File::from(stdout.expect("a stdout pipe"))
            .read_to_string(&mut output)
            .expect("its output");
        let canonical = dir.canonicalize().expect("exists");
        assert_eq!(output.trim_end(), canonical.to_str().expect("UTF-8"));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        assert_eq!(rt.block_on(child.wait()).expect("reaped"), ProcessExit::Code(0));
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_dropped_child_is_reaped_without_an_orphan_scan() {
        use crate::proc::{SpawnIo, Spawner};
        let cmd = SpawnCommand {
            program: "/bin/sleep".into(),
            args: vec!["30".into()],
            cwd: std::env::temp_dir(),
            env: vec![],
            session: Session::Group,
            raw_args: false,
        };
        let child = Spawner::global()
            .unwrap()
            .spawn(cmd, SpawnIo::Pipes(PipeSetup::default()))
            .await
            .unwrap();
        let pid = child.pid();
        drop(child);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while crate::proc::inspect_macos::group_and_zombie(pid).is_some() {
                tokio::task::yield_now().await
            }
        })
        .await
        .expect("gone, including its zombie");
    }

    /// macOS lacks `/proc` and `ps` lacks `sigignore`. Perl exposes inherited ignored signals
    /// in `%SIG`, so it can reproduce the relevant bits of Linux's `SigIgn`.
    #[cfg(target_os = "linux")]
    const IGNORED_SIGNALS: &str = "grep SigIgn /proc/self/status";
    #[cfg(not(target_os = "linux"))]
    const IGNORED_SIGNALS: &str = r#"exec perl -MPOSIX -e 'my $m = 0; for (["QUIT", SIGQUIT], ["USR1", SIGUSR1]) { $m |= 1 << ($_->[1] - 1) if ($SIG{$_->[0]} // "") eq "IGNORE" } printf "SigIgn: %x\n", $m'"#;

    fn ignored_in(io: ChildIo) -> u64 {
        use std::io::Read;

        let fd = match io.0 {
            imp::Io::Pipes { stdout, .. } => stdout.expect("a stdout pipe"),
            imp::Io::Pty { master } => master,
        };
        let mut output = Vec::new();
        // A PTY's master ends with EIO once the child closed the terminal: what came before counts.
        let _ = std::fs::File::from(fd).read_to_end(&mut output);
        let output = String::from_utf8_lossy(&output);
        let mask = output
            .lines()
            .find_map(|line| line.trim().strip_prefix("SigIgn:"))
            .unwrap_or_else(|| panic!("no SigIgn line: {output:?}"));
        u64::from_str_radix(mask.trim(), 16).expect("a hexadecimal mask")
    }

    #[test]
    #[allow(
        unsafe_code,
        reason = "the test makes the process ignore SIGQUIT, as a background job does, and SIGUSR1"
    )]
    fn children_start_with_the_signals_ned_ignores_at_their_defaults() {
        // SAFETY: signal(2) with SIG_IGN; no handler runs, and the old dispositions are put back below.
        let previous = unsafe { libc::signal(libc::SIGQUIT, libc::SIG_IGN) };
        // SAFETY: as above.
        let previous_usr1 = unsafe { libc::signal(libc::SIGUSR1, libc::SIG_IGN) };
        let cmd = SpawnCommand {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), IGNORED_SIGNALS.into()],
            cwd: std::env::temp_dir(),
            env: vec![("PATH".into(), "/usr/bin:/bin".into())],
            session: Session::Group,
            raw_args: false,
        };
        let setup = PipeSetup {
            stdin: false,
            stdout: true,
            stderr: Stderr::Null,
            ..PipeSetup::default()
        };
        let mut pipe_job = spawn_pipes(&cmd, &resolve(&cmd).unwrap(), setup).expect("spawns");
        let size = crate::pty::PtySize::of_cells(80, 24, 8, 16);
        let resolved = resolve(&cmd).unwrap();
        let mut pty_job = spawn_pty(&cmd, &resolved, size, PtyUse::Command).expect("spawns");
        let pipe_ignored = ignored_in(pipe_job.take_io().expect("its descriptors"));
        let pty_ignored = ignored_in(pty_job.take_io().expect("its descriptors"));
        // SAFETY: as above.
        unsafe {
            libc::signal(libc::SIGQUIT, previous);
            libc::signal(libc::SIGUSR1, previous_usr1);
        }
        // SIGUSR1 checks that the reset extends beyond the signals a background shell ignores.
        let checked = (1 << (libc::SIGQUIT - 1)) | (1 << (libc::SIGUSR1 - 1));
        assert_eq!(pipe_ignored & checked, 0, "the pipe job's {pipe_ignored:#x}");
        assert_eq!(pty_ignored & checked, 0, "the PTY job's {pty_ignored:#x}");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        assert_eq!(
            rt.block_on(pipe_job.wait()).expect("reaped"),
            ProcessExit::Code(0)
        );
        assert_eq!(rt.block_on(pty_job.wait()).expect("reaped"), ProcessExit::Code(0));
    }

    #[test]
    fn debug_output_never_shows_the_environment() {
        let cmd = SpawnCommand {
            program: "git".into(),
            args: vec!["fetch".into()],
            cwd: PathBuf::from("/"),
            env: vec![("TOKEN".into(), "hunter2".into())],
            session: Session::New,
            raw_args: false,
        };
        let shown = format!("{cmd:?}");
        assert!(
            shown.contains("env_variables: 1") && !shown.contains("hunter2"),
            "{shown}"
        );
    }
}

#[cfg(test)]
#[cfg(windows)]
mod windows_tests {
    use std::fs;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use tokio_util::bytes::Bytes;

    use super::*;
    use crate::proc::windows::{Process, wait_for_marker};
    use crate::proc::{SpawnIo, Spawner};
    use crate::pty::{OutputHandler, PtyIo, PtySize, Stream};

    const SLEEPER: &str = "NED_TEST_SPAWN_SLEEPER";

    fn scratch(name: &str) -> crate::test_tools::Scratch {
        crate::test_tools::Scratch::new(&format!("spawn-{name}")).expect("the scratch directory is created")
    }

    #[test]
    fn an_empty_path_entry_names_no_directory() {
        let dir = scratch("empty-entry");
        for file in ["tool.exe", "batch.cmd"] {
            fs::write(dir.join(file), "").expect("written");
        }
        let find =
            |program: &str, path: &str| find_program(OsStr::new(program), Some(OsStr::new(path)), &dir);
        for program in ["tool", "tool.exe", "batch"] {
            for path in [
                "",
                ";",
                r"C:\nowhere;",
                r";C:\nowhere",
                r"C:\nowhere;;C:\nowhere",
                r#"C:\nowhere;"""#,
            ] {
                let found = find(program, path);
                assert_eq!(
                    found.expect_err("not on that PATH").kind(),
                    io::ErrorKind::NotFound,
                    "{program} {path:?}"
                );
            }
        }
        assert_eq!(find(r".\tool", "").expect("a path"), dir.join("tool.exe"));
        assert_eq!(
            find("tool", r"C:\nowhere;.").expect("PATH names `.`"),
            dir.join("tool.exe")
        );
    }

    struct Ran {
        output: Vec<(Stream, Bytes)>,
        exit: ProcessExit,
    }

    impl Ran {
        fn text(&self) -> String {
            let bytes: Vec<u8> = self.output.iter().flat_map(|(_, b)| b.to_vec()).collect();
            String::from_utf8_lossy(&bytes).into_owned()
        }
    }

    type Output = Option<(Stream, Bytes)>;

    struct Collect(mpsc::Sender<Output>);

    impl OutputHandler for Collect {
        fn output(&mut self, stream: Stream, bytes: Bytes) {
            let _ = self.0.send(Some((stream, bytes)));
        }

        fn finished(&mut self) {
            let _ = self.0.send(None);
        }
    }

    fn command(program: &str, args: &[&str], raw_args: bool) -> SpawnCommand {
        SpawnCommand {
            program: OsString::from(program),
            args: args.iter().map(OsString::from).collect(),
            cwd: std::env::temp_dir(),
            env: std::env::vars_os().collect(),
            session: Session::Group,
            raw_args,
        }
    }

    fn sleeper(session: Session, ready: &Path) -> SpawnCommand {
        let exe = std::env::current_exe().expect("the test binary");
        let mut cmd = command(
            &exe.to_string_lossy(),
            &[
                "proc::spawn::windows_tests::the_sleeper",
                "--exact",
                "--test-threads=1",
            ],
            false,
        );
        cmd.env
            .push((OsString::from(SLEEPER), ready.as_os_str().to_owned()));
        cmd.session = session;
        cmd
    }

    /// If ping inherits the write handle, the reader waits about two seconds for EOF.
    #[test]
    fn a_std_spawn_meanwhile_keeps_no_job_output_open() {
        use std::io::Read as _;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let stop = Arc::new(AtomicBool::new(false));
        let others = {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut children: Vec<std::process::Child> = Vec::new();
                while !stop.load(Ordering::Acquire) {
                    children.retain_mut(|child| matches!(child.try_wait(), Ok(None)));
                    if children.len() < 40 {
                        let mut ping = Command::new("ping.exe");
                        ping.args(["-n", "3", "127.0.0.1"])
                            .stdin(std::process::Stdio::null())
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null());
                        children.push(ned_base::spawn_lock::spawn(&mut ping).expect("ping starts"));
                    }
                    std::thread::yield_now();
                }
                children
            })
        };
        let setup = PipeSetup {
            stdout: true,
            ..PipeSetup::default()
        };
        let mut slow = Vec::new();
        for _ in 0..40 {
            let cmd = command("cmd.exe", &["/D", "/C", "echo hi"], false);
            let mut child = spawn_pipes(&cmd, &resolve(&cmd).unwrap(), setup).expect("the job starts");
            let Some(ChildIo(imp::Io::Pipes {
                stdout: Some(stdout), ..
            })) = child.take_io()
            else {
                panic!("a stdout pipe");
            };
            let began = Instant::now();
            let mut out = Vec::new();
            fs::File::from(stdout)
                .read_to_end(&mut out)
                .expect("read to its end");
            if began.elapsed() > Duration::from_millis(1500) {
                slow.push(began.elapsed());
            }
        }
        stop.store(true, Ordering::Release);
        for mut other in others.join().expect("the other thread") {
            let _ = other.kill();
            let _ = other.wait();
        }
        assert!(slow.is_empty(), "outputs held open by another child: {slow:?}");
    }

    #[test]
    fn the_sleeper() {
        if let Some(marker) = std::env::var_os(SLEEPER) {
            fs::write(marker, "").unwrap();
            std::thread::sleep(Duration::from_secs(60));
        }
    }

    async fn start(
        cmd: SpawnCommand,
        io: SpawnIo,
        takes_input: bool,
    ) -> (Child, PtyIo, mpsc::Receiver<Output>) {
        let spawner = Spawner::global().expect("the spawner");
        let mut child = spawner.spawn(cmd, io).await.expect("the job starts");
        let pty = PtyIo::new(takes_input || !matches!(io, SpawnIo::Pipes(_)));
        let (sender, received) = mpsc::channel();
        pty.start(
            "ned-pty-test".to_owned(),
            child.pid(),
            child.take_io().expect("its I/O"),
            Box::new(Collect(sender)),
        )
        .expect("the actor starts");
        (child, pty, received)
    }

    fn wait_for_output(output: &mpsc::Receiver<Output>, marker: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut text = String::new();
        while !text.contains(marker) {
            let left = deadline.saturating_duration_since(Instant::now());
            let Ok(Some((_, bytes))) = output.recv_timeout(left) else {
                panic!("waiting for {marker:?} in {text:?}");
            };
            text.push_str(&String::from_utf8_lossy(&bytes));
        }
    }

    fn run(
        cmd: SpawnCommand,
        io: SpawnIo,
        input: Option<&'static [u8]>,
        during: impl FnOnce(&Child, &PtyIo, &mpsc::Receiver<Output>),
    ) -> Ran {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        runtime.block_on(async move {
            let (mut child, pty, received) = start(cmd, io, input.is_some()).await;
            if let Some(input) = input {
                pty.write(Bytes::from_static(input)).expect("queued");
                pty.close_input();
            }
            during(&child, &pty, &received);
            let exit = tokio::time::timeout(Duration::from_secs(30), child.wait())
                .await
                .expect("the job ends in time")
                .expect("its exit");
            pty.process_exited();
            let mut output = Vec::new();
            while let Some(chunk) = received
                .recv_timeout(Duration::from_secs(10))
                .expect("the actor goes on")
            {
                output.push(chunk);
            }
            Ran { output, exit }
        })
    }

    const ECHO: &str = "NED_TEST_SPAWN_ECHO";

    /// The first five arguments are `argv[0]`, the test name and three harness flags.
    #[test]
    fn the_echo() {
        if std::env::var_os(ECHO).is_some() {
            for arg in std::env::args_os().skip(5) {
                eprintln!("[{}]", arg.to_string_lossy());
            }
        }
    }

    #[test]
    fn arguments_reach_a_program_as_the_c_runtime_reads_them() {
        let words = [
            "plain",
            "two words",
            "",
            r#"say "hi""#,
            r"C:\dir\",
            r"C:\my dir\",
            r#"a\"b"#,
        ];
        let exe = std::env::current_exe().expect("the test binary");
        let mut args = vec![
            "proc::spawn::windows_tests::the_echo",
            "--exact",
            "--test-threads=1",
            "--nocapture",
        ];
        args.extend(words);
        let mut cmd = command(&exe.to_string_lossy(), &args, false);
        cmd.env.push((OsString::from(ECHO), OsString::from("1")));
        let ran = run(
            cmd,
            SpawnIo::Pipes(PipeSetup {
                stdin: false,
                stdout: false,
                stderr: Stderr::Pipe,
                ..PipeSetup::default()
            }),
            None,
            |_, _, _| {},
        );
        let stderr: Vec<u8> = ran
            .output
            .iter()
            .filter(|(stream, _)| *stream == Stream::Stderr)
            .flat_map(|(_, b)| b.to_vec())
            .collect();
        let lines: Vec<String> = String::from_utf8_lossy(&stderr)
            .lines()
            .map(str::to_owned)
            .collect();
        let expected: Vec<String> = words.iter().map(|word| format!("[{word}]")).collect();
        assert_eq!(lines, expected);
        assert_eq!(ran.exit, ProcessExit::Code(0));
    }

    #[test]
    fn a_batch_file_runs_in_cmd_with_its_arguments_literal() {
        let dir = scratch("batch");
        fs::write(dir.join("show.cmd"), "@echo off\r\necho [%1] [%2]\r\n").expect("written");
        let mut cmd = command("show", &["a & b", "100%PATH%"], false);
        cmd.cwd = dir.clone();
        cmd.env.retain(|(name, _)| !name.eq_ignore_ascii_case("PATH"));
        cmd.env
            .push((OsString::from("PATH"), dir.clone().into_os_string()));
        let ran = run(
            cmd,
            SpawnIo::Pipes(PipeSetup {
                stdin: false,
                stdout: true,
                stderr: Stderr::IntoStdout,
                ..PipeSetup::default()
            }),
            None,
            |_, _, _| {},
        );
        assert_eq!(ran.text(), "[\"a & b\"] [\"100%PATH%\"]\r\n");
    }

    #[test]
    fn a_batch_file_finds_its_programs_on_the_path_alone() {
        let (bin, folder) = (scratch("batch-bin"), scratch("batch-folder"));
        fs::write(bin.join("tool.cmd"), "@echo off\r\ncall ned-test-inner\r\n").expect("written");
        fs::write(folder.join("ned-test-inner.cmd"), "@echo planted\r\n").expect("written");
        let mut path = bin.clone().into_os_string();
        path.push(";");
        let text = |program: &str, args: &[&str], own: Option<&str>| {
            let mut cmd = command(program, args, true);
            cmd.cwd = folder.clone();
            cmd.env.retain(|(name, _)| {
                !name.eq_ignore_ascii_case("PATH")
                    && !name.eq_ignore_ascii_case("NoDefaultCurrentDirectoryInExePath")
            });
            cmd.env.push(("PATH".into(), path.clone()));
            if let Some(value) = own {
                cmd.env
                    .push(("NoDefaultCurrentDirectoryInExePath".into(), value.into()));
            }
            let setup = PipeSetup {
                stdin: false,
                stdout: true,
                stderr: Stderr::Null,
                ..PipeSetup::default()
            };
            run(cmd, SpawnIo::Pipes(setup), None, |_, _, _| {}).text()
        };
        let system_cmd = std::env::var("ComSpec").expect("cmd.exe");
        assert_eq!(text("tool", &[], None), "", "not on the PATH");
        assert_eq!(
            text(&system_cmd, &["/D", "/C", "ned-test-inner"], None),
            "planted\r\n",
            "a typed line"
        );
        fs::write(bin.join("ned-test-inner.cmd"), "@echo installed\r\n").expect("written");
        assert_eq!(text("tool", &[], None), "installed\r\n");
        assert_eq!(
            text("tool", &[], Some("1")),
            "installed\r\n",
            "the user's own setting"
        );
    }

    #[test]
    fn an_interrupt_ends_a_pipe_job_as_ctrl_break_does() {
        for session in [Session::Group, Session::New] {
            let dir = scratch("interrupt");
            let ready = dir.join("ready");
            let ran = run(
                sleeper(session, &ready),
                SpawnIo::Pipes(PipeSetup::default()),
                None,
                |child, _, _| {
                    wait_for_marker(&ready);
                    match child.group().signal(GroupSignal::Interrupt) {
                        Ok(()) => {}
                        // A job with a console of its own while this process has one: nothing reaches it.
                        Err(err) if err.kind() == io::ErrorKind::Unsupported && session == Session::New => {
                            child.group().signal(GroupSignal::Kill).expect("killed instead");
                        }
                        Err(err) => panic!("{session:?}: {err}"),
                    }
                },
            );
            assert!(ran.exit.killed(), "{session:?}: {:?}", ran.exit);
        }
    }

    #[test]
    fn a_pty_job_reads_its_input_and_its_foreground_is_its_running_command() {
        let ran = run(
            command("cmd.exe", &["/D", "/Q", "/K"], false),
            SpawnIo::Pty(PtySize::of_cells(80, 24, 8, 16)),
            None,
            |child, pty, output| {
                pty.resize(PtySize::of_cells(100, 30, 8, 16));
                pty.write(Bytes::from_static(b"ping -n 30 127.0.0.1\r"))
                    .expect("typed");
                // The process snapshot can see ping before it joins the console.
                // Wait for a reply that cannot be the command line echoed by cmd.
                wait_for_output(output, "TTL=");
                let foreground = pty.foreground_group().expect("ping runs in the console");
                assert_ne!(foreground, child.group());
                assert!(
                    child.group().members().contains(&foreground.id()),
                    "ping is in the job"
                );
                let ping = Process::open(foreground.id()).expect("the running ping");
                child
                    .group()
                    .signal(GroupSignal::Interrupt)
                    .expect("Ctrl-C typed");
                ping.wait_for_exit();
                pty.write(Bytes::from_static(b"exit 5\r")).expect("typed");
            },
        );
        assert_eq!(ran.exit, ProcessExit::Code(5), "{:?}", ran.text());
    }

    #[test]
    fn terminal_and_server_applications_outlive_editor_exit_and_termination() {
        use std::os::windows::process::CommandExt as _;
        use std::process::Stdio;
        use windows_sys::Win32::System::Threading::DETACHED_PROCESS;

        const TEST: &str = "proc::spawn::windows_tests::terminal_and_server_applications_outlive_editor_exit_and_termination";
        const ROLE: &str = "NED_TEST_TERMINAL_ROLE";
        let exe = std::env::current_exe().unwrap();
        match std::env::var(ROLE).as_deref() {
            Ok(role @ ("terminal" | "server")) => {
                crate::proc::contain_editor().unwrap();
                let mut leader = command(&exe.to_string_lossy(), &["--exact", TEST], false);
                leader.cwd = std::env::current_dir().unwrap();
                leader.env.retain(|(name, _)| name != ROLE);
                leader.env.push((ROLE.into(), "leader".into()));
                let io = if role == "server" {
                    SpawnIo::Pipes(PipeSetup {
                        independent_children: true,
                        ..PipeSetup::default()
                    })
                } else {
                    leader.session = Session::New;
                    SpawnIo::Terminal(PtySize::of_cells(80, 24, 8, 16))
                };
                run(leader, io, None, |child, pty, _| {
                    wait_for_marker(Path::new("app.ready"));
                    assert_eq!(child.group().members(), [child.pid()]);
                    assert!(pty.foreground_group().is_none(), "do not kill the detached app");
                    fs::write("leader.pid", child.pid().to_string()).unwrap();
                    fs::write("ready", "").unwrap();
                    wait_for_marker(Path::new("quit"));
                    child.group().signal(GroupSignal::HangUp).unwrap();
                });
            }
            Ok("leader") => {
                let mut app = Command::new(exe);
                app.args(["--exact", TEST])
                    .env(ROLE, "app")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .creation_flags(DETACHED_PROCESS);
                ned_base::spawn_lock::spawn(&mut app).unwrap().wait().unwrap();
            }
            Ok("app") => {
                fs::write("app.pid", std::process::id().to_string()).unwrap();
                fs::write("app.ready", "").unwrap();
                wait_for_marker(Path::new("save"));
                fs::write("saved", "").unwrap();
            }
            _ => {
                let root = scratch("terminal-lifetime");
                for (role, action) in [("terminal", "quit"), ("terminal", "kill"), ("server", "kill")] {
                    let dir = root.join(format!("{role}-{action}"));
                    fs::create_dir(&dir).unwrap();
                    let mut cmd = Command::new(&exe);
                    cmd.args(["--exact", TEST]).current_dir(&dir).env(ROLE, role);
                    let mut editor = ned_base::spawn_lock::spawn(&mut cmd).unwrap();
                    wait_for_marker(&dir.join("ready"));
                    let process = |name: &str| {
                        let pid = fs::read_to_string(dir.join(name)).unwrap().parse().unwrap();
                        Process::open(pid).unwrap()
                    };
                    let leader = process("leader.pid");
                    let app = process("app.pid");
                    assert!(leader.runs());
                    if action == "quit" {
                        fs::write(dir.join("quit"), "").unwrap();
                        assert!(editor.wait().unwrap().success());
                    } else {
                        editor.kill().unwrap();
                        editor.wait().unwrap();
                    }
                    leader.wait_for_exit();
                    assert!(app.runs(), "the detached app died on {action}");
                    fs::write(dir.join("save"), "").unwrap();
                    app.wait_for_exit();
                    assert!(dir.join("saved").exists());
                }
            }
        }
    }

    mod terminal_exit {
        use std::fmt::Write as _;

        use super::*;
        use crate::env::shell::ShellKind;
        use crate::machine_load::ProcessTree;
        use crate::proc::inspect_windows::processes;

        const TEST: &str =
            "proc::spawn::windows_tests::terminal_exit::terminal_processes_end_with_a_terminated_editor";
        const ROLE: &str = "NED_TEST_TERMINAL_EXIT";
        const MARKERS: &str = "NED_TEST_TERMINAL_MARKERS";

        /// Open one terminal at a time to pair each host with its program.
        fn hosts() -> Vec<Pid> {
            processes()
                .unwrap()
                .into_iter()
                .filter(|entry| {
                    entry.parent == std::process::id()
                        && (entry.name.eq_ignore_ascii_case("conhost.exe")
                            || entry.name.eq_ignore_ascii_case("OpenConsole.exe"))
                })
                .map(|entry| entry.pid)
                .collect()
        }

        // MSYS can fork an intermediate process to run cat. The console tells us
        // which Windows processes are still attached after exec.
        fn record_children(pids: &mut String, pid: Pid, name: &str, expected: &str) {
            let members = crate::test_tools::windows_console::members(pid).unwrap();
            let mut found = false;
            for entry in processes().unwrap() {
                let child = entry.pid;
                if child == pid || child == std::process::id() || !members.contains(&child) {
                    continue;
                }
                found |= entry.name.eq_ignore_ascii_case(expected);
                let image = entry.name.to_string_lossy();
                writeln!(pids, "{child} {name} child {image} (parent {})", entry.parent).unwrap();
            }
            assert!(found, "no {expected} on the console of {name} {pid}: {members:?}");
        }

        fn open_terminals() {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let mut terminals = Vec::new();
            let mut pids = String::new();
            let dir = std::env::current_dir().unwrap();
            let mut open = |name: &str, mut cmd: SpawnCommand, io| {
                cmd.session = Session::New;
                // A killed editor cannot release a drive letter mapped for cmd if TEMP is a share.
                cmd.cwd = if ShellKind::of(&cmd.program) == ShellKind::Cmd {
                    crate::dirs::system_drive_root().unwrap()
                } else {
                    dir.clone()
                };
                let before = hosts();
                let (child, pty, output) = runtime.block_on(start(cmd, io, true));
                let pid = child.pid();
                let mut added = hosts();
                added.retain(|pid| !before.contains(pid));
                let [host] = added.as_slice() else {
                    panic!("{name} ({pid}) expected one new console host, found {added:?}");
                };
                writeln!(pids, "{pid} {name}\n{host} conhost for {name}").unwrap();
                terminals.push((child, pty.clone()));
                (pid, pty, output)
            };
            let size = PtySize::of_cells(80, 24, 8, 16);
            let shell = SpawnIo::Shell(size);
            let terminal = SpawnIo::Terminal(size);
            // The inner cmd stays at its prompt. Even without Git this checks an attached
            // process outside the terminal leader's job.
            let cmd = command("cmd.exe", &["/d", "/k", "cmd.exe /d /k echo cmd-ready"], true);
            let (pid, _, output) = open("cmd.exe", cmd, shell);
            wait_for_output(&output, "cmd-ready");
            let mut shells = vec![(pid, "cmd.exe", "cmd.exe")];
            let ps = command(
                "powershell.exe",
                &["-NoProfile", "-NoExit", "-Command", "Write-Host ps-ready"],
                false,
            );
            wait_for_output(&open("powershell.exe", ps, shell).2, "ps-ready");

            match crate::test_tools::git_for_windows_installed() {
                Ok(false) => {
                    println!("Skipping cat.exe, bash.exe and sh.exe. Git for Windows was not found.")
                }
                Err(err) => fs::write("git-error", err.to_string()).unwrap(),
                Ok(true) => {
                    let mut cat = command("cat", &["-E"], false);
                    cat.program = crate::test_tools::posix_tool("cat");
                    let (_, pty, output) = open("cat.exe", cat, terminal);
                    pty.write(Bytes::from_static(b"line\r")).unwrap();
                    // Only cat appends the dollar sign. The console echoes the input too.
                    wait_for_output(&output, "line$");

                    // The file contents distinguish cat's output from console echo.
                    fs::write("cat-input", "cat-ready").unwrap();
                    // The trailing builtin keeps bash alive while cat reads the terminal.
                    let script = "/usr/bin/stty raw -echo && /usr/bin/cat cat-input -; :";
                    let mut bash = command("bash", &["--noprofile", "--norc", "-c", script], false);
                    bash.program = crate::test_tools::posix_tool("bash");
                    let (pid, pty, output) = open("bash.exe", bash, shell);
                    wait_for_output(&output, "cat-ready");
                    pty.write(Bytes::from_static(b"reading")).unwrap();
                    wait_for_output(&output, "reading");
                    shells.push((pid, "bash.exe", "cat.exe"));

                    // The marker precedes exec. Wait for cat to record the input too.
                    let script = "/usr/bin/stty raw -echo && printf ready && exec /usr/bin/cat > keys";
                    let mut sh = command("sh", &["-c", script], false);
                    sh.program = crate::test_tools::posix_sh();
                    let (pid, pty, output) = open("sh.exe", sh, terminal);
                    wait_for_output(&output, "ready");
                    pty.write(Bytes::from_static(b"recorded")).unwrap();
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while !fs::read_to_string("keys").is_ok_and(|keys| keys == "recorded") {
                        assert!(Instant::now() < deadline, "cat did not record the input");
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    shells.push((pid, "sh.exe", "cat.exe"));
                }
            }

            // /b avoids opening a window. The helper leaves the console itself. /wait keeps
            // this cmd alive so its terminal is still open when the editor dies.
            let line = format!(r#"start "" /b /wait "%NED_TEST_TERMINAL_EXE%" --exact {TEST}"#);
            let mut cmd = command("cmd.exe", &["/d", "/v:off", "/c", &line], true);
            cmd.env.retain(|(name, _)| name != ROLE);
            cmd.env.push((ROLE.into(), "detached".into()));
            cmd.env.push((MARKERS.into(), dir.clone().into_os_string()));
            cmd.env.push((
                "NED_TEST_TERMINAL_EXE".into(),
                std::env::current_exe().unwrap().into_os_string(),
            ));
            open("cmd.exe /c start", cmd, shell);
            wait_for_marker(Path::new("detached.ready"));
            for (pid, name, expected) in shells {
                record_children(&mut pids, pid, name, expected);
            }
            fs::write("pids", pids).unwrap();
            fs::write("ready", "").unwrap();
            // Keep every Child and PtyIo live. No hang-up or destructor runs in the editor.
            wait_for_marker(Path::new("stop"));
        }

        #[allow(unsafe_code, reason = "only the helper started by cmd leaves its console")]
        fn detached_helper() {
            // SAFETY: FreeConsole takes no arguments and detaches only this process.
            assert_ne!(unsafe { windows_sys::Win32::System::Console::FreeConsole() }, 0);
            let dir = PathBuf::from(std::env::var_os(MARKERS).unwrap());
            fs::write(dir.join("detached.pid"), std::process::id().to_string()).unwrap();
            fs::write(dir.join("detached.ready"), "").unwrap();
            wait_for_marker(&dir.join("stop"));
            fs::write(dir.join("survived"), "").unwrap();
        }

        fn check_exit(role: &str) -> Vec<String> {
            let dir = scratch(&format!("terminal-exit-{role}"));
            let mut cmd = Command::new(std::env::current_exe().unwrap());
            cmd.args(["--exact", TEST, "--nocapture"])
                .current_dir(&*dir)
                .env(ROLE, role);
            // This outer job stays open through the observation. Its guard also covers
            // failures before the editor can report any PIDs, including the detached app.
            let tree = ProcessTree::new().unwrap();
            tree.prepare(&mut cmd);
            let mut editor = ned_base::spawn_lock::spawn(&mut cmd).unwrap();
            tree.adopt(&mut editor).unwrap();
            wait_for_marker(&dir.join("ready"));
            let pids = fs::read_to_string(dir.join("pids")).unwrap();
            let attached: Vec<_> = pids
                .lines()
                .map(|line| {
                    let (pid, _) = line.split_once(' ').unwrap();
                    let process = Process::open(pid.parse().unwrap()).unwrap();
                    assert!(process.runs(), "{line} exited before the editor");
                    (line, process)
                })
                .collect();
            let detached = fs::read_to_string(dir.join("detached.pid")).unwrap();
            let app = Process::open(detached.parse().unwrap()).unwrap();
            assert!(app.runs());

            assert!(editor.try_wait().unwrap().is_none());
            // Child::kill calls TerminateProcess on the editor alone. Killing the tree would mask leaks.
            editor.kill().unwrap();
            editor.wait().unwrap();
            println!("{} {role} alive=false", editor.id());
            let deadline = Instant::now() + Duration::from_secs(10);
            while attached.iter().any(|(_, process)| process.runs()) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            let mut failures = Vec::new();
            for (line, process) in &attached {
                let runs = process.runs();
                println!("{role} {line} alive={runs}");
                if runs {
                    failures.push(format!("{role} {line} still alive after ten seconds"));
                }
            }
            let runs = app.runs();
            println!("{role} {detached} detached helper (no console) alive={runs}");
            if runs {
                fs::write(dir.join("stop"), "").unwrap();
                app.wait_for_exit();
            }
            if !dir.join("survived").exists() {
                failures.push(format!("{role} detached helper did no work after exit"));
            }
            let git_error = dir.join("git-error");
            if git_error.try_exists().unwrap() {
                let message = fs::read_to_string(git_error).unwrap();
                failures.push(format!("{role} cannot locate Git for Windows tools: {message}"));
            }
            failures
        }

        #[test]
        fn terminal_processes_end_with_a_terminated_editor() {
            match std::env::var(ROLE).as_deref() {
                Ok("editor") => {
                    crate::proc::contain_editor().unwrap();
                    open_terminals();
                }
                Ok("harness") => open_terminals(),
                Ok("detached") => detached_helper(),
                _ => {
                    let mut failures = check_exit("editor");
                    failures.extend(check_exit("harness"));
                    assert!(failures.is_empty(), "{failures:#?}");
                }
            }
        }
    }
}
