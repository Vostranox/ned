// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `ned-spawn` serializes spawns and Linux orphan scans so a child is registered before
//! the next scan. Its own `SIGCHLD` runtime outlives the runtimes requesting children.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::future::Future;
use std::io;
use std::sync::OnceLock;

use ned_base::{CancelToken, Role, spawn_named, thread, trace};
use tokio::sync::{mpsc, oneshot};

use super::share_drive::Lease;
use super::spawn::{Child, PipeSetup, Resolved, SpawnCommand, is_batch, resolve, spawn_pipes};
use super::{Pid, reap};
use crate::pty::PtySize;
use crate::pty::open::{PtyUse, spawn_pty};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SpawnIo {
    Pipes(PipeSetup),
    Pty(PtySize),
    /// An interactive terminal or agent. Applications it launches can outlive the session.
    Terminal(PtySize),
    /// On Windows hang up the shell first so it cannot start the next command on its line.
    Shell(PtySize),
}

enum Request {
    Spawn {
        cmd: SpawnCommand,
        io: SpawnIo,
        claim: Option<(CancelToken, oneshot::Sender<()>)>,
        reply: oneshot::Sender<io::Result<Child>>,
    },
    /// Scan for orphans now: an owner gave up a child that may have exited already.
    Reap,
    #[cfg(all(unix, not(target_os = "linux")))]
    Wait(Pid),
    ReleaseShare(String),
    #[cfg(feature = "test-hooks")]
    Pause(hooks::Pause),
}

#[derive(Debug)]
pub struct Spawner {
    requests: mpsc::UnboundedSender<Request>,
    thread: Pid,
}

static SPAWNER: OnceLock<Spawner> = OnceLock::new();

impl Spawner {
    pub fn global() -> io::Result<&'static Spawner> {
        if let Some(spawner) = SPAWNER.get() {
            return Ok(spawner);
        }
        let started = Spawner::start()?;
        // Two first callers may race: the spare spawner's thread ends as its last sender drops here.
        Ok(SPAWNER.get_or_init(|| started))
    }

    fn start() -> io::Result<Spawner> {
        if let Err(err) = reap::become_subreaper() {
            tracing::warn!(target: "ned_platform", %err, "orphans of jobs will escape to init");
        }
        let (requests, queue) = mpsc::unbounded_channel();
        let (ready, started) = crossbeam_channel::bounded(1);
        spawn_named("ned-spawn".to_owned(), Role::Spawner, move || serve(queue, ready))?;
        let thread = started
            .recv()
            .map_err(|_| io::Error::other("the spawner thread ended as it started"))??;
        Ok(Spawner { requests, thread })
    }

    /// The kernel thread id of `ned-spawn` on Linux (0 elsewhere), used to attribute forks to the spawner.
    pub fn thread_id(&self) -> Pid {
        self.thread
    }

    /// Queues immediately. Dropping the future before its turn cancels the spawn.
    /// Dropping it after launch but before taking the child kills the group.
    pub fn spawn(
        &self,
        cmd: SpawnCommand,
        io: SpawnIo,
    ) -> impl Future<Output = io::Result<Child>> + Send + 'static {
        self.queue(cmd, io, None)
    }

    /// Withdraw a queued launch. Once the spawner claims it, the supervisor
    /// needs the child even on cancellation to run its normal signal sequence.
    pub async fn spawn_cancellable(
        &self,
        cmd: SpawnCommand,
        io: SpawnIo,
        cancel: &CancelToken,
    ) -> io::Result<Option<Child>> {
        let (claim, mut claimed) = oneshot::channel();
        let answer = self.queue(cmd, io, Some((cancel.clone(), claim)));
        tokio::select! {
            result = &mut claimed => {
                if result.is_err() && cancel.is_cancelled() {
                    return Ok(None);
                }
            }
            () = cancel.cancelled() => {
                claimed.close();
                if claimed.try_recv().is_err() {
                    return Ok(None);
                }
            }
        }
        answer.await.map(Some)
    }

    fn queue(
        &self,
        cmd: SpawnCommand,
        io: SpawnIo,
        claim: Option<(CancelToken, oneshot::Sender<()>)>,
    ) -> impl Future<Output = io::Result<Child>> + Send + 'static {
        let (reply, answer) = oneshot::channel();
        let queued = self
            .requests
            .send(Request::Spawn {
                cmd,
                io,
                claim,
                reply,
            })
            .is_ok();
        async move {
            if !queued {
                return Err(gone());
            }
            answer.await.unwrap_or_else(|_| Err(gone()))
        }
    }

    /// Queues subsequent requests behind the pause until the guard drops.
    #[cfg(feature = "test-hooks")]
    pub fn pause(&self) -> hooks::Paused {
        let (paused, pause) = hooks::Paused::new();
        let _ = self.requests.send(Request::Pause(pause));
        paused
    }
}

pub(crate) fn poke_reaper() {
    if let Some(spawner) = SPAWNER.get() {
        let _ = spawner.requests.send(Request::Reap);
    }
}

/// On systems without an orphan scan, keep waiting for this specific child.
#[cfg(all(unix, not(target_os = "linux")))]
pub(crate) fn wait_abandoned(pid: Pid) {
    if let Some(spawner) = SPAWNER.get() {
        let _ = spawner.requests.send(Request::Wait(pid));
    }
}

/// Queue releases behind earlier spawns. Release directly if the spawner is gone.
pub(crate) fn release_share(key: String) {
    if key.is_empty() {
        return;
    }
    match SPAWNER.get() {
        Some(spawner) => {
            if let Err(mpsc::error::SendError(Request::ReleaseShare(key))) =
                spawner.requests.send(Request::ReleaseShare(key))
            {
                super::share_drive::release(&key);
            }
        }
        None => super::share_drive::release(&key),
    }
}

fn gone() -> io::Error {
    io::Error::other("the spawner thread is gone")
}

fn serve(mut queue: mpsc::UnboundedReceiver<Request>, ready: crossbeam_channel::Sender<io::Result<Pid>>) {
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(err) => {
            let _ = ready.send(Err(err));
            return;
        }
    };
    let me = reap::current_tid();
    runtime.block_on(async move {
        let mut exits = ChildExits::listen();
        let _ = ready.send(Ok(me));
        let mut held = VecDeque::new();
        loop {
            let request = match held.pop_front() {
                Some(request) => request,
                None => tokio::select! {
                    request = queue.recv() => match request {
                        Some(request) => request,
                        None => break,
                    },
                    () = exits.next() => {
                        reap::reap_orphans(me);
                        continue;
                    }
                },
            };
            match request {
                Request::Spawn { reply, .. } if reply.is_closed() => {}
                Request::Spawn {
                    cmd,
                    io,
                    claim,
                    reply,
                } => {
                    if let Some((cancel, claim)) = claim
                        && (cancel.is_cancelled() || claim.send(()).is_err())
                    {
                        continue;
                    }
                    // An owner that left meanwhile gets nothing: dropping its child kills it.
                    let _ = reply.send(spawn_contained(&cmd, io));
                }
                Request::Reap => reap::reap_orphans(me),
                #[cfg(all(unix, not(target_os = "linux")))]
                Request::Wait(pid) => {
                    tokio::spawn(super::spawn::wait_abandoned(pid));
                }
                Request::ReleaseShare(key) => super::share_drive::release(&key),
                #[cfg(feature = "test-hooks")]
                Request::Pause(pause) => {
                    // A second pause also holds earlier requests.
                    pause.note(held.iter());
                    held.extend(pause.hold(&mut queue).await);
                }
            }
        }
    });
}

/// A panic must fail only this request. Every job uses the same spawner.
fn spawn_contained(cmd: &SpawnCommand, io: SpawnIo) -> io::Result<Child> {
    trace::catch(|| {
        let gated = crate::env::for_child(&cmd.env).map(|env| SpawnCommand { env, ..cmd.clone() });
        let cmd = gated.as_ref().unwrap_or(cmd);
        let mut resolved = resolve(cmd)?;
        let (started, lease) = match in_network_folder(cmd, &mut resolved)? {
            Some((cmd, lease)) => (Cow::Owned(cmd), lease),
            None => (Cow::Borrowed(cmd), None),
        };
        let mut child = match io {
            SpawnIo::Pipes(setup) => spawn_pipes(&started, &resolved, setup),
            SpawnIo::Pty(size) => spawn_pty(&started, &resolved, size, PtyUse::Command),
            SpawnIo::Terminal(size) => spawn_pty(&started, &resolved, size, PtyUse::Terminal),
            SpawnIo::Shell(size) => spawn_pty(&started, &resolved, size, PtyUse::Shell),
        }?;
        if let Some(lease) = lease {
            child.hold_share(lease);
        }
        Ok(child)
    })
    .unwrap_or_else(|panic| {
        thread::report_contained(Role::Spawner, &panic);
        Err(io::Error::other(format!("the spawn panicked: {}", panic.message)))
    })
}

/// Without `SIGCHLD`, orphans wait for the next explicit scan request.
struct ChildExits(Option<imp::Stream>);

impl ChildExits {
    fn listen() -> ChildExits {
        match imp::listen() {
            Ok(stream) => ChildExits(Some(stream)),
            Err(err) => {
                tracing::warn!(target: "ned_platform", %err, "orphans are reaped only when owners let go");
                ChildExits(None)
            }
        }
    }

    async fn next(&mut self) {
        if let Some(stream) = &mut self.0 {
            if imp::next(stream).await {
                return;
            }
            self.0 = None;
        }
        std::future::pending().await
    }
}

#[cfg(feature = "test-hooks")]
pub mod hooks {
    use std::ffi::OsString;
    use std::sync::Arc;

    use parking_lot::Mutex;
    use tokio::sync::{mpsc, oneshot};

    use super::Request;

    #[derive(Debug)]
    pub struct Paused {
        resume: Option<oneshot::Sender<()>>,
        held: Arc<Mutex<Vec<Vec<OsString>>>>,
    }

    impl Paused {
        pub(super) fn new() -> (Paused, Pause) {
            let (resume, resumed) = oneshot::channel();
            let held = Arc::default();
            let pause = Pause {
                resumed,
                held: Arc::clone(&held),
            };
            let paused = Paused {
                resume: Some(resume),
                held,
            };
            (paused, pause)
        }

        pub fn holds(&self, arg: &str) -> bool {
            self.held.lock().iter().any(|argv| argv.iter().any(|a| a == arg))
        }
    }

    impl Drop for Paused {
        fn drop(&mut self) {
            if let Some(resume) = self.resume.take() {
                let _ = resume.send(());
            }
        }
    }

    pub(super) struct Pause {
        resumed: oneshot::Receiver<()>,
        held: Arc<Mutex<Vec<Vec<OsString>>>>,
    }

    impl Pause {
        pub(super) fn note<'a>(&self, requests: impl IntoIterator<Item = &'a Request>) {
            let mut held = self.held.lock();
            for request in requests {
                if let Request::Spawn { cmd, .. } = request {
                    held.push(cmd.args.clone());
                }
            }
        }

        pub(super) async fn hold(mut self, queue: &mut mpsc::UnboundedReceiver<Request>) -> Vec<Request> {
            let mut held = Vec::new();
            loop {
                tokio::select! {
                    _ = &mut self.resumed => return held,
                    request = queue.recv() => match request {
                        Some(request) => {
                            self.note([&request]);
                            held.push(request);
                        }
                        None => return held,
                    },
                }
            }
        }
    }
}

#[cfg(unix)]
mod imp {
    use std::io;

    use tokio::signal::unix::{Signal, SignalKind, signal};

    pub(super) type Stream = Signal;

    pub(super) fn listen() -> io::Result<Stream> {
        signal(SignalKind::child())
    }

    pub(super) async fn next(stream: &mut Stream) -> bool {
        stream.recv().await.is_some()
    }
}

/// Windows has no zombies to reap, so the stream never wakes.
#[cfg(windows)]
mod imp {
    use std::io;

    pub(super) struct Stream;

    #[expect(
        clippy::unnecessary_wraps,
        reason = "the signature of the Unix stream, which can fail to listen"
    )]
    pub(super) fn listen() -> io::Result<Stream> {
        // Otherwise jobs can inherit ned's setting and ignore console interrupts.
        crate::proc::windows::stop_ignoring_ctrl_c();
        Ok(Stream)
    }

    pub(super) async fn next(_stream: &mut Stream) -> bool {
        std::future::pending().await
    }
}

/// cmd needs a drive letter for a UNC folder, but `wsl.exe` cannot translate that letter.
/// Pass the Linux path via `--cd` for the same distribution. Use the cached default
/// because waiting on `wsl.exe` here would block every spawn.
fn in_network_folder(
    cmd: &SpawnCommand,
    resolved: &mut Resolved,
) -> io::Result<Option<(SpawnCommand, Option<Lease>)>> {
    use crate::env::shell::{self, ShellKind};
    // On Unix a path starting with `//` can be local.
    if !cfg!(windows) {
        return Ok(None);
    }
    let Some(folder) = shell::network_folder(&cmd.cwd.to_string_lossy()) else {
        return Ok(None);
    };
    let kind = ShellKind::of(&cmd.program);
    // PATHEXT can select a batch file for a bare name. Keep the resolved program when mapping the drive.
    if kind != ShellKind::Cmd && !is_batch(&resolved.program) {
        return Ok(None);
    }
    let mut started = cmd.clone();
    if let Some((distro, path)) = crate::remote::wsl::share_parts(&folder)
        && let Some(args) = shell::wsl_line_in(kind, &cmd.args, &distro, crate::remote::wsl::known_default)
    {
        started
            .env
            .retain(|(name, _)| !name.eq_ignore_ascii_case(shell::WSL_DIR_VAR));
        started
            .env
            .push((OsString::from(shell::WSL_DIR_VAR), OsString::from(path)));
        started.args = args;
    }
    let (lease, dir) = super::share_drive::lease(&folder).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("cmd cannot start in {folder}: no drive letter for its share ({err})"),
        )
    })?;
    resolved.cwd.clone_from(&dir);
    started.cwd = dir;
    Ok(Some((started, Some(lease))))
}

#[cfg(all(test, windows))]
pub(super) fn check_share_spawns(folder: &std::path::Path) {
    use super::spawn::{RESOLUTIONS, Session};
    let tools = crate::test_tools::Scratch::new("share-commands").unwrap();
    std::fs::write(
        tools.join("share-test.cmd"),
        "@if /i not \"%CD:~1%\"==\":\\tmp\" exit /b 5\r\n@exit /b 0\r\n",
    )
    .unwrap();
    let system = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
    let path = std::env::join_paths([&*tools, &system]).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    for program in ["hostname.exe", "share-test"] {
        let mut env: Vec<_> = std::env::vars_os()
            .filter(|(k, _)| !k.eq_ignore_ascii_case("PATH"))
            .collect();
        env.push(("PATH".into(), path.clone()));
        let cmd = SpawnCommand {
            program: program.into(),
            args: Vec::new(),
            cwd: folder.to_owned(),
            env,
            session: Session::Group,
            raw_args: false,
        };
        for io in [
            SpawnIo::Pipes(PipeSetup::default()),
            SpawnIo::Pty(PtySize::of_cells(80, 24, 8, 16)),
        ] {
            RESOLUTIONS.set(0);
            let mut child = spawn_contained(&cmd, io).unwrap();
            let status = rt.block_on(child.wait()).unwrap();
            assert_eq!(status, super::ProcessExit::Code(0), "{program} {io:?}");
            assert_eq!(RESOLUTIONS.get(), 1, "{program} {io:?}");
        }
    }
}

#[cfg(all(test, unix))]
mod for_itself_tests {
    use std::ffi::{OsStr, OsString};
    use std::io::Read;

    use super::*;
    use crate::proc::spawn::{Session, Stderr, imp};

    #[test]
    fn a_child_never_sees_the_variables_ned_set_for_itself() {
        crate::env::note_for_itself(OsStr::new("NED_TEST_SPAWN_FOR_ITSELF"), OsStr::new("ned"), None);
        crate::env::note_for_itself(
            OsStr::new("NED_TEST_SPAWN_FOR_ITSELF_BEFORE"),
            OsStr::new("ned"),
            Some(OsString::from("before")),
        );
        let mut env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
        env.extend(
            [
                ("NED_TEST_SPAWN_FOR_ITSELF", "ned"),
                ("NED_TEST_SPAWN_FOR_ITSELF_BEFORE", "ned"),
                ("NED_TEST_SPAWN_USERS", "mine"),
            ]
            .map(|(name, value)| (OsString::from(name), OsString::from(value))),
        );
        let cmd = SpawnCommand {
            program: "env".into(),
            args: Vec::new(),
            cwd: std::env::temp_dir(),
            env,
            session: Session::Group,
            raw_args: false,
        };
        let setup = PipeSetup {
            stdin: false,
            stdout: true,
            stderr: Stderr::Null,
            ..PipeSetup::default()
        };
        let mut child = spawn_contained(&cmd, SpawnIo::Pipes(setup)).expect("env runs");
        let imp::Io::Pipes { stdout, .. } = child.take_io().expect("its descriptors").0 else {
            panic!("pipes");
        };
        let mut printed = String::new();
        std::fs::File::from(stdout.expect("a stdout pipe"))
            .read_to_string(&mut printed)
            .expect("its environment");
        let lines: Vec<&str> = printed
            .lines()
            .filter(|l| l.starts_with("NED_TEST_SPAWN"))
            .collect();
        assert_eq!(
            lines,
            [
                "NED_TEST_SPAWN_FOR_ITSELF_BEFORE=before",
                "NED_TEST_SPAWN_USERS=mine"
            ],
            "{printed}"
        );
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        drop(rt.block_on(child.wait()));
    }
}
