// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Run jobs in remote directories through a local transport. Short jobs share the host's
//! session quota (OpenSSH `MaxSessions`). Long-lived jobs skip that wait.
//! A persistent relay avoids starting a costly first hop such as `wsl.exe` for each job.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use ned_base::ErrorKind;
use ned_platform::env::shell::{ShellKind, windows_command_line};
use ned_platform::fs::ssh::{Connection, is_remote};
use ned_platform::proc::GroupSignal;
use ned_platform::remote::host::HostInfo;
use ned_platform::remote::process::{Fed, Preamble, is_shell};
use ned_platform::remote::relay::{Abort, Pieces, Streamed};
use ned_platform::remote::{self as host_side, host, process};
use tokio::sync::{OwnedSemaphorePermit, watch};
use tokio_util::bytes::Bytes;

use crate::jobs::{ExitInfo, ExitStatus, JobError, Service};
use crate::kill::KillPolicy;
use crate::output::{OutputBatch, OutputSink, OutputStream};
use crate::spec::{Capture, ChildContext, JobIo, JobSpec, Session};

/// The exit status `ssh` reports for itself: it was stopped, or the connection failed.
pub const SSH_ENDED: i32 = 255;

pub fn is_remote_job(spec: &JobSpec) -> bool {
    is_remote(&spec.cwd)
}

#[derive(Debug)]
pub struct RemoteJob {
    /// Program running on the host, before wrapping it in the transport.
    pub(crate) program: OsString,
    session: Option<OwnedSemaphorePermit>,
    /// Whether `wsl.exe` runs it directly, with no preamble ([`process::wsl_terminal`]).
    direct: bool,
    /// The requested captures, before piping the transport's preamble.
    io: JobIo,
    rt: tokio::runtime::Handle,
    group: Arc<RemoteGroup>,
    relay: Option<Relayed>,
}

impl RemoteJob {
    pub(crate) fn compile_group(&self, context: ChildContext) -> Option<Arc<RemoteGroup>> {
        (context == ChildContext::Compile && !self.direct).then(|| Arc::clone(&self.group))
    }

    pub(crate) fn take_relay(&mut self) -> Option<Relayed> {
        self.relay.take()
    }

    /// The sink holds the session permit until exit and handles host cleanup if `ssh` dies.
    pub(crate) fn wrap(self, sink: Box<dyn OutputSink>, service: Weak<Service>) -> Box<dyn OutputSink> {
        if self.direct {
            return sink;
        }
        Box::new(RemoteSink {
            inner: Some(CaptureFilter::new(sink, &self.io)),
            preamble: Preamble::new(),
            stream: OutputStream::Stdout,
            job: self,
            service,
        })
    }
}

pub(crate) struct Relayed {
    group: Arc<RemoteGroup>,
    dir: PathBuf,
    argv: Vec<OsString>,
    env: Vec<(OsString, OsString)>,
    input: Option<Bytes>,
    merged: bool,
}

impl std::fmt::Debug for Relayed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Relayed")
            .field("dir", &self.dir)
            .field("input", &self.input.as_ref().map(Bytes::len))
            .field("merged", &self.merged)
            .finish_non_exhaustive()
    }
}

impl Relayed {
    pub(crate) async fn stream<P: Pieces>(&self, abort: Abort, out: P) -> Streamed<P> {
        process::stream(
            &self.group.conn,
            &self.group.info,
            &self.dir,
            &self.argv,
            &self.env,
            self.input.clone(),
            self.merged,
            abort,
            out,
        )
        .await
    }

    /// Returns whether the group ID arrived in time, even if signalling failed.
    pub(crate) async fn signal(&self, signal: GroupSignal, limit: Duration) -> bool {
        let Some(group) = self.group.announced(limit).await else {
            return false;
        };
        self.group.signal(group, signal).await;
        true
    }
}

#[derive(Debug)]
pub(crate) struct RemoteGroup {
    conn: Arc<Connection>,
    info: Arc<HostInfo>,
    output: watch::Sender<HostOutput>,
    /// The policy or the sink has taken responsibility for cleanup. Keep the id for every attempt.
    cleanup_started: AtomicBool,
}

#[derive(Debug, Default)]
struct HostOutput {
    group: Option<u32>,
    drained: bool,
}

impl RemoteGroup {
    async fn announced(&self, limit: Duration) -> Option<u32> {
        let mut output = self.output.subscribe();
        let known = output.wait_for(|o| o.group.is_some() || o.drained);
        tokio::time::timeout(limit, known).await.ok()?.ok()?.group
    }

    /// No more output can announce a group.
    pub(crate) fn finish_output(&self) {
        self.output.send_modify(|o| o.drained = true);
    }

    pub(crate) async fn drained(&self) {
        let mut output = self.output.subscribe();
        let _ = output.wait_for(|o| o.drained).await;
    }

    async fn signal(&self, group: u32, signal: GroupSignal) {
        if let Err(err) = process::signal_group(&self.conn, &self.info, group, signal_name(signal)).await {
            tracing::debug!(target: "ned_proc", %err, "the remote job's group was not signalled");
        }
    }

    /// The compiler can outlive the transport. Only the host can confirm its group is gone.
    pub(crate) async fn escalate(&self, policy: &KillPolicy) -> bool {
        let Some(last) = policy.steps.last() else {
            return false;
        };
        let Some(group) = self.announced(REMOTE_SIGNAL_WAIT).await else {
            return false;
        };
        self.cleanup_started.store(true, Ordering::Release);
        let budget = policy.steps.iter().map(|(_, wait)| *wait).sum();
        // A timeout can cut the policy short. Give the last signal a separate request.
        self.stop(group, &policy.steps, budget).await
            || self
                .stop(group, std::slice::from_ref(last), REMOTE_SIGNAL_WAIT)
                .await
    }

    async fn stop(&self, group: u32, steps: &[(GroupSignal, Duration)], limit: Duration) -> bool {
        let steps = steps.iter().map(|&(signal, wait)| (signal_name(signal), wait));
        let stop = process::stop_group(&self.conn, &self.info, group, steps);
        match tokio::time::timeout(limit, stop).await {
            Ok(Ok(gone)) => return gone,
            Ok(Err(err)) => tracing::debug!(target: "ned_proc", %err, "remote stop failed"),
            Err(_) => tracing::debug!(target: "ned_proc", "remote stop timed out"),
        }
        false
    }
}

fn signal_name(signal: GroupSignal) -> &'static str {
    match signal {
        GroupSignal::Interrupt => "INT",
        GroupSignal::HangUp => "HUP",
        GroupSignal::Terminate => "TERM",
        GroupSignal::Kill => "KILL",
    }
}

/// `Some` says whether to merge stderr. Jobs that can prompt or need more input can't use a relay.
fn relayed_io(spec: &JobSpec) -> Option<bool> {
    let JobIo::Pipes { stdin, stderr, .. } = spec.io else {
        return None;
    };
    let short = (!stdin || spec.input.is_some())
        && spec.session == Session::Group
        && matches!(spec.context, ChildContext::Git | ChildContext::Job);
    short.then_some(stderr == Capture::MergeIntoStdout)
}

struct CaptureFilter {
    inner: Box<dyn OutputSink>,
    stdout: bool,
    stderr: bool,
}

impl CaptureFilter {
    fn new(inner: Box<dyn OutputSink>, io: &JobIo) -> CaptureFilter {
        let kept = |capture: Capture| capture != Capture::Discard;
        let (stdout, stderr) = match *io {
            JobIo::Pipes { stdout, stderr, .. } => (kept(stdout), kept(stderr)),
            JobIo::Pty { .. } => (true, true),
        };
        CaptureFilter {
            inner,
            stdout,
            stderr,
        }
    }

    fn keeps(&self, stream: OutputStream) -> bool {
        match stream {
            OutputStream::Stderr => self.stderr,
            OutputStream::Stdout | OutputStream::Pty => self.stdout,
        }
    }
}

impl OutputSink for CaptureFilter {
    fn batch(&mut self, batch: OutputBatch) {
        if self.keeps(batch.stream) {
            self.inner.batch(batch);
        }
    }

    fn ended(&mut self, stream: OutputStream) {
        if self.keeps(stream) {
            self.inner.ended(stream);
        }
    }

    fn start_failed(&mut self, error: &JobError) {
        self.inner.start_failed(error);
    }

    fn exited(&mut self, info: &ExitInfo) {
        self.inner.exited(info);
    }
}

/// Rewrites the spec for the local transport. Race this against cancellation and kill requests
/// because connecting can wait for a password.
pub async fn localize(spec: &mut JobSpec) -> Result<RemoteJob, JobError> {
    let failed = |err: io::Error| JobError::Spawn {
        program: spec.program.to_string_lossy().into_owned(),
        kind: ErrorKind::of_io(&err),
        message: err.to_string(),
    };
    let (conn, name) = host_side::connection_of(&spec.cwd).ok_or_else(|| {
        failed(io::Error::new(
            io::ErrorKind::Unsupported,
            "no remote hosts in this process",
        ))
    })?;
    let info = host::ready(&conn).await.map_err(failed)?;
    let pty = matches!(spec.io, JobIo::Pty { .. });
    let lasting = pty || matches!(spec.io, JobIo::Pipes { stdin: true, .. }) && spec.input.is_none();
    let env = host_env(spec, pty);
    let argv = shell_argv(spec, &info.shell, &env).unwrap_or_else(|| {
        std::iter::once(info.program(&spec.program))
            .chain(spec.args.iter().cloned())
            .collect()
    });
    let dir = name.host_path(&info.home);
    if let Some(program) = argv.first() {
        installed(&conn, &info, &dir, program).await?;
    }
    let session = if lasting {
        None
    } else {
        info.session(&spec.cancel).await
    };
    let direct = pty
        .then(|| process::wsl_terminal(&conn, &info, &dir, &argv, &env))
        .flatten();
    let is_direct = direct.is_some();
    let command = direct.unwrap_or_else(|| process::command(&conn, &info, &dir, &argv, &env, pty));
    let group = Arc::new(RemoteGroup {
        conn,
        info,
        output: watch::Sender::new(HostOutput::default()),
        cleanup_started: AtomicBool::new(false),
    });
    let relay = relayed_io(spec)
        .filter(|_| group.conn.relays_jobs())
        .map(|merged| Relayed {
            group: Arc::clone(&group),
            dir: dir.clone(),
            argv: argv.clone(),
            env: env.clone(),
            input: match spec.io {
                JobIo::Pipes { stdin: true, .. } => spec.input.clone(),
                _ => None,
            },
            merged,
        });
    spec.program = command.program;
    spec.args = command.args;
    // The requested directory exists on the host. The local transport just needs a valid cwd.
    spec.cwd = std::env::temp_dir();
    spec.extra_env
        .extend(command.env.into_iter().map(|(name, value)| (name, Some(value))));
    let io = spec.io;
    // Even a silent job announces the group to stop on the host through stdout.
    if let JobIo::Pipes {
        stdout: stdout @ Capture::Discard,
        ..
    } = &mut spec.io
    {
        *stdout = Capture::Stream;
    }
    Ok(RemoteJob {
        program: argv[0].clone(),
        session,
        direct: is_direct,
        io,
        rt: tokio::runtime::Handle::current(),
        group,
        relay,
    })
}

/// A tool missing at probe time may have been installed since.
async fn installed(conn: &Connection, info: &HostInfo, dir: &Path, program: &OsStr) -> Result<(), JobError> {
    let Some(name) = program.to_str() else {
        return Ok(());
    };
    if !host::TOOLS.contains(&name) || info.tool(name).is_some() {
        return Ok(());
    }
    match info.installed_in(conn, dir, name).await {
        Ok(false) => Err(JobError::Spawn {
            program: name.to_owned(),
            kind: ErrorKind::NotFound,
            message: format!("it is not installed on {}", conn.label()),
        }),
        // If the check failed, let the job report the error.
        Ok(true) | Err(_) => Ok(()),
    }
}

/// Interactive terminals use the host's login shell. Preserve explicit terminal commands and
/// scripts, except that command lines from Windows shells need the host's `/bin/sh`.
fn shell_argv(spec: &JobSpec, host_shell: &OsStr, env: &[(OsString, OsString)]) -> Option<Vec<OsString>> {
    let login = || {
        // A trusted project's SHELL reaches the host in the job environment.
        let shell = env
            .iter()
            .find_map(|(name, value)| (name == "SHELL").then_some(value.as_os_str()))
            .unwrap_or(host_shell);
        let shell = if shell.is_empty() {
            OsStr::new("/bin/sh")
        } else {
            shell
        };
        vec![shell.to_owned(), OsString::from("-l")]
    };
    let kind = ShellKind::of(&spec.program);
    if kind.is_windows() {
        return match windows_command_line(kind, &spec.args) {
            Some(line) => Some(["/bin/sh", "-c", &line].map(OsString::from).to_vec()),
            None if spec.context == ChildContext::Term => Some(login()),
            None => None,
        };
    }
    if !is_shell(&spec.program) {
        return None;
    }
    if spec.context == ChildContext::Term {
        let explicit_login = spec.program == "/bin/sh" && process::login_shell()[1..] == spec.args;
        return (explicit_login || can_use_login_shell(&spec.args)).then(login);
    }
    takes_line_first(&spec.args).then(|| {
        std::iter::once(OsString::from("/bin/sh"))
            .chain(spec.args.iter().cloned())
            .collect()
    })
}

fn takes_line_first(args: &[OsString]) -> bool {
    args.first().is_some_and(|first| first == "-c")
}

/// Quote non-terminal commands for the shell that will read them after [`localize`].
pub fn line_shell(program: &OsStr, args: &[OsString], dir: &Path) -> ShellKind {
    let kind = ShellKind::of(program);
    let replaced = if kind.is_windows() {
        windows_command_line(kind, args).is_some()
    } else {
        is_shell(program) && takes_line_first(args)
    };
    if replaced && is_remote(dir) {
        ShellKind::Posix
    } else {
        kind
    }
}

/// Remote terminals never get local integration scripts. Any startup code belongs to the caller.
fn can_use_login_shell(args: &[OsString]) -> bool {
    for word in args.iter().map(|arg| arg.to_string_lossy()) {
        if matches!(&*word, "--rcfile" | "--init-file" | "--init-command") {
            return false;
        } else if let Some(long) = word.strip_prefix("--") {
            if matches!(long, "command" | "commands") || long.contains('=') {
                return false;
            }
        } else if let Some(flags) = word.strip_prefix('-') {
            if flags.contains(['c', 'C']) {
                return false;
            }
        } else {
            return false;
        }
    }
    true
}

/// The host's login shell supplies `PATH`. SSH sends `TERM` with the `-tt` request.
/// `ZDOTDIR` and `NED_*` belong to the local installation.
fn host_env(spec: &JobSpec, pty: bool) -> Vec<(OsString, OsString)> {
    let mut env: Vec<(OsString, OsString)> = Vec::with_capacity(spec.extra_env.len() + 1);
    if !pty {
        env.push((OsString::from("TERM"), OsString::from("dumb")));
    }
    // A later removal cancels a project setting without changing the host's own environment.
    for (i, (name, value)) in spec.extra_env.iter().enumerate() {
        if let Some(value) = value
            && for_host(name)
            && !spec.extra_env[i + 1..].iter().any(|(later, _)| later == name)
        {
            env.push((name.clone(), value.clone()));
        }
    }
    env
}

fn for_host(name: &OsStr) -> bool {
    let bytes = name.as_encoded_bytes();
    !(ned_platform::env::same_name(name, OsStr::new("PATH"))
        || bytes == b"ZDOTDIR"
        || bytes.starts_with(b"NED_"))
}

const REMOTE_SIGNAL_WAIT: Duration = Duration::from_secs(10);

struct RemoteSink {
    inner: Option<CaptureFilter>,
    preamble: Preamble,
    stream: OutputStream,
    job: RemoteJob,
    service: Weak<Service>,
}

impl RemoteSink {
    /// Let the I/O thread handle a consumer panic, but keep the wrapper alive for host cleanup.
    fn pass_on(&mut self, batch: OutputBatch) {
        let Some(inner) = &mut self.inner else {
            return;
        };
        if let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| inner.batch(batch))) {
            self.inner = None;
            std::panic::resume_unwind(panic);
        }
    }

    fn stop_group(&mut self, info: &ExitInfo) {
        if !matches!(info.status, ExitStatus::Signal(_) | ExitStatus::Code(SSH_ENDED)) {
            return;
        }
        let Some(group) = self.job.group.output.borrow().group else {
            return;
        };
        let host = Arc::clone(&self.job.group);
        if host.cleanup_started.swap(true, Ordering::AcqRel) {
            return;
        }
        // Register before the job leaves the table so shutdown waits for the signal.
        let killing = self.service.upgrade().map(|service| service.begin_kill());
        self.job.rt.spawn(async move {
            let signal = host.signal(group, GroupSignal::Terminate);
            if tokio::time::timeout(REMOTE_SIGNAL_WAIT, signal).await.is_err() {
                tracing::debug!(target: "ned_proc", "the remote job's group was not signalled in time");
            }
            drop(killing);
        });
    }
}

impl OutputSink for RemoteSink {
    fn batch(&mut self, batch: OutputBatch) {
        if batch.stream == OutputStream::Stderr {
            return self.pass_on(batch);
        }
        self.stream = batch.stream;
        if let Fed::Output { group, rest } = self.preamble.feed(batch.bytes) {
            if group.is_some() {
                self.job.group.output.send_modify(|o| o.group = group);
            }
            if !rest.is_empty() {
                self.pass_on(OutputBatch {
                    stream: batch.stream,
                    bytes: rest,
                });
            }
        }
    }

    fn ended(&mut self, stream: OutputStream) {
        // An incomplete preamble can still yield a diagnostic on this stream at exit.
        if (stream == OutputStream::Stderr || self.preamble.is_done())
            && let Some(inner) = &mut self.inner
        {
            inner.ended(stream);
        }
    }

    fn start_failed(&mut self, error: &JobError) {
        if let Some(inner) = &mut self.inner {
            inner.start_failed(error);
        }
    }

    fn ending(&mut self, info: &ExitInfo) {
        self.stop_group(info);
    }

    fn exited(&mut self, info: &ExitInfo) {
        if !self.preamble.is_done() {
            // Without a complete preamble, have the next job check the connection.
            if info.status == ExitStatus::Code(SSH_ENDED) {
                self.job.group.info.suspect();
            }
            let held = self.preamble.flush();
            if !held.is_empty() {
                let stream = self.stream;
                self.pass_on(OutputBatch { stream, bytes: held });
            }
        }
        self.job.session.take();
        self.stop_group(info);
        if let Some(inner) = &mut self.inner {
            inner.exited(info);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(program: &str, context: ChildContext) -> JobSpec {
        spec_with(program, &["-l"], context)
    }

    fn spec_with(program: &str, args: &[&str], context: ChildContext) -> JobSpec {
        JobSpec {
            program: OsString::from(program),
            args: args.iter().map(OsString::from).collect(),
            cwd: "/ssh:h:/srv".into(),
            context,
            extra_env: vec![
                (OsString::from("PATH"), Some(OsString::from("/local/bin"))),
                (OsString::from("RUST_LOG"), Some(OsString::from("debug"))),
                (OsString::from("NED_TERMINAL"), Some(OsString::from("t1"))),
                (OsString::from("PAGER"), None),
            ],
            io: JobIo::Pipes {
                stdin: false,
                stdout: crate::Capture::Stream,
                stderr: crate::Capture::MergeIntoStdout,
            },
            input: None,
            label: program.to_owned(),
            session: crate::Session::Group,
            owner: crate::Owner::Editor,
            kill: crate::KillPolicy::compile(),
            cancel: ned_base::CancelToken::detached(),
            query_on_exit: false,
        }
    }

    #[test]
    fn a_remote_job_takes_the_jobs_variables_but_the_hosts_path() {
        let job = spec("make", ChildContext::Compile);
        assert!(is_remote_job(&job));
        assert_eq!(for_host(OsStr::new("Path")), !ned_platform::RUNNING_ON_WINDOWS);
        let env = host_env(&job, false);
        assert_eq!(
            env,
            [
                (OsString::from("TERM"), OsString::from("dumb")),
                (OsString::from("RUST_LOG"), OsString::from("debug")),
            ]
        );
        assert!(!host_env(&job, true).iter().any(|(name, _)| name == "TERM"));
    }

    fn shell_argv(spec: &JobSpec) -> Option<Vec<OsString>> {
        super::shell_argv(spec, OsStr::new("/bin/fish"), &host_env(spec, true))
    }

    #[test]
    fn remote_startup_commands_keep_their_shell_and_arguments() {
        let host = OsStr::new("/bin/zsh");
        for (program, args) in [
            ("fish", ["-C", "source env.fish"]),
            ("fish", ["--init-command", "source env.fish"]),
            ("bash", ["--rcfile", "env.bash"]),
        ] {
            let spec = spec_with(program, &args, ChildContext::Term);
            assert_eq!(super::shell_argv(&spec, host, &[]), None, "{program} {args:?}");
        }
        let plain = spec("fish", ChildContext::Term);
        assert_eq!(
            super::shell_argv(&plain, host, &[]),
            Some(vec![host.to_owned(), OsString::from("-l")])
        );
    }

    #[test]
    fn a_windows_shell_on_a_host_is_the_hosts_sh() {
        let words = |words: &[&str]| Some(words.iter().map(OsString::from).collect::<Vec<_>>());
        let cmd = r"C:\WINDOWS\system32\cmd.exe";
        assert_eq!(
            shell_argv(&spec_with(
                cmd,
                &["/D", "/S", "/C", "\"make -k\""],
                ChildContext::Compile
            )),
            words(&["/bin/sh", "-c", "make -k"]),
            "compile in a distribution's folder: its sh runs the line, not the path to cmd"
        );
        assert_eq!(
            shell_argv(&spec_with(
                "pwsh",
                &["-NoProfile", "-Command", "fd -e rs"],
                ChildContext::Job
            )),
            words(&["/bin/sh", "-c", "fd -e rs"])
        );
        assert_eq!(
            shell_argv(&spec_with(
                cmd,
                &["/D", "/S", "/C", "\"make\""],
                ChildContext::Term
            )),
            words(&["/bin/sh", "-c", "make"]),
            "compile in a terminal"
        );
        let login = Some(["/bin/fish", "-l"].map(OsString::from).to_vec());
        assert_eq!(
            shell_argv(&spec_with(
                "powershell.exe",
                &["-NoLogo", "-NoExit", "-Command", ". ned.ps1"],
                ChildContext::Term
            )),
            login,
            "a terminal's PowerShell is the host's login shell"
        );
        assert_eq!(shell_argv(&spec_with(cmd, &["/D"], ChildContext::Term)), login);
    }

    #[test]
    fn a_lines_names_are_quoted_for_the_shell_that_reads_it() {
        let folder = Path::new("/ssh:h:/srv");
        let shells: [(&str, &[&str]); 9] = [
            ("/bin/sh", &["-c"]),
            ("/usr/bin/fish", &["-c"]),
            ("nu", &["-c"]),
            ("cmd.exe", &["/D", "/S", "/C"]),
            ("pwsh", &["-NoProfile", "-Command"]),
            ("/usr/bin/fish", &["-e", "-c"]),
            ("nu", &["--commands"]),
            ("pwsh", &["-NoExit", "-Command"]),
            ("fish.exe", &["-c"]),
        ];
        for (program, flags) in shells {
            let args: Vec<OsString> = flags.iter().map(OsString::from).collect();
            let own = ShellKind::of(OsStr::new(program));
            let whole: Vec<&str> = flags.iter().copied().chain(["make"]).collect();
            let runs = shell_argv(&spec_with(program, &whole, ChildContext::Job))
                .map_or(own, |argv| ShellKind::of(&argv[0]));
            assert_eq!(
                line_shell(OsStr::new(program), &args, folder),
                runs,
                "{program} {flags:?} on a host"
            );
            let local = line_shell(OsStr::new(program), &args, Path::new("/srv"));
            assert_eq!(local, own, "{program} {flags:?} here");
        }
    }
}
