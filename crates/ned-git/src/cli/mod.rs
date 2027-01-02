// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Run Git commands through the job service. Cancellation stops reads immediately
//! but gives writes and network commands time to clean up.

pub mod args;
pub mod display;
pub mod version;

use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use ned_base::CancelToken;
use ned_proc::output::shown::ShownText;
use ned_proc::{
    Capture, ChildContext, Collector, ExitInfo, ExitStatus, JobHandle, JobIo, JobSpec, Jobs, KillPolicy,
    Observer, OutputSink, Owner, Session,
};
use tokio::sync::{OnceCell, OwnedRwLockWriteGuard, RwLock, watch};
use tokio_util::bytes::Bytes;

use self::version::{GitVersion, ProgramKey, Versions};
use crate::error::GitError;
use crate::programs::{Guard, Programs};
use crate::repo::class::Classes;

/// The capture limit applies separately to stdout and stderr.
pub const OUTPUT_LIMIT: usize = 64 << 20;

/// A whole status, exported patch or mail series stays in memory until the job finishes.
pub const BULK_LIMIT: usize = 128 << 20;

// Startup checks have a deadline. A quiet transfer may still be making progress.
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

pub const OWNER: Owner = Owner::Feature("git");

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Input {
    #[default]
    None,
    Bytes(Bytes),
    /// A pipe that stays open for later writes (the sleeping editor reads its answer from it).
    Open,
}

/// A fresh observer for each attempt, alongside any editor or progress observer.
pub trait OutputLog: std::fmt::Debug + Send + Sync {
    fn watcher(self: Arc<Self>) -> Watcher;
}

/// Live state of a logged command. Output is bounded independently of the final capture.
#[derive(Debug, Default)]
pub struct Activity {
    pub job: Option<JobHandle>,
    pub editing: bool,
    /// The editor opened and the index check let other writes proceed.
    pub released_lane: bool,
    pub probe: Option<&'static str>,
    pub internal: bool,
    log: Option<Arc<dyn OutputLog>>,
    tail: std::collections::VecDeque<u8>,
}

impl Activity {
    pub(crate) fn output(&mut self, bytes: &[u8]) {
        const LIMIT: usize = 64 * 1024;
        let keep = LIMIT.saturating_sub(bytes.len());
        self.tail.drain(..self.tail.len().saturating_sub(keep));
        self.tail.extend(&bytes[bytes.len().saturating_sub(LIMIT)..]);
    }

    /// A copy for decoding off the I/O thread.
    pub fn tail(&self) -> Bytes {
        if let Some(step) = self.probe {
            return Bytes::from_static(step.as_bytes());
        }
        crate::ops::editor_lines(self.tail.iter().copied().collect()).0
    }
}

#[derive(Clone, Copy, Debug)]
enum Prefix {
    Literal,
    Magic,
    User,
}

#[derive(Debug)]
pub(crate) struct WorktreeMove {
    jobs: Option<Arc<RwLock<()>>>,
    held: OnceCell<OwnedRwLockWriteGuard<()>>,
}

impl WorktreeMove {
    pub(crate) fn new(jobs: Option<Arc<RwLock<()>>>) -> Self {
        Self {
            jobs,
            held: OnceCell::new(),
        }
    }

    async fn acquire(&self, cancel: &CancelToken) -> Result<(), GitError> {
        if let Some(jobs) = &self.jobs {
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(GitError::Cancelled),
                _ = self.held.get_or_init(|| Arc::clone(jobs).write_owned()) => {}
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct Invocation {
    args: Vec<OsString>,
    global: Vec<OsString>,
    cwd: Option<PathBuf>,
    pub(crate) moving: Option<Arc<WorktreeMove>>,
    classes: Classes,
    /// Parts the writer wants to publish together before the rest of the affected scopes.
    pub(crate) first: crate::Scopes,
    prefix: Prefix,
    input: Input,
    env: Vec<(OsString, Option<OsString>)>,
    limit: usize,
    session: Session,
    pub(crate) silence_limit: bool,
    pub(crate) activity: OnceLock<watch::Sender<Activity>>,
}

impl Invocation {
    pub fn new<I, S>(classes: Classes, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        let mut args: Vec<_> = args.into_iter().map(Into::into).collect();
        let mut input = Input::None;
        // Revision walks take path filters after a -- line on stdin. Read all commits
        // together so limits, graph edges and rename detection still apply to the whole set.
        // A newline in a path cannot be quoted in this format.
        if classes.is_read()
            && matches!(
                args.first().and_then(|arg| arg.to_str()),
                Some("log" | "show" | "diff")
            )
            && let Some(at) = args.iter().position(|arg| arg == "--")
            && !crate::ops::path_args_fit(&args[at + 1..])
            && args[at + 1..]
                .iter()
                .all(|arg| !arg.as_encoded_bytes().contains(&b'\n'))
        {
            let mut filters = Vec::new();
            for arg in args.drain(at..) {
                filters.extend(arg.as_encoded_bytes());
                filters.push(b'\n');
            }
            args.push("--stdin".into());
            input = Input::Bytes(filters.into());
        }
        Self {
            args,
            global: Vec::new(),
            cwd: None,
            moving: None,
            classes,
            first: crate::Scopes::empty(),
            prefix: Prefix::Literal,
            input,
            env: Vec::new(),
            limit: OUTPUT_LIMIT,
            session: Session::Group,
            silence_limit: true,
            activity: OnceLock::new(),
        }
    }

    pub fn read<I, S>(args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        Self::new(Classes::READ, args)
    }

    /// Neither the checkout nor its registration can be a long-lived child's cwd.
    /// Keep the linked checkout's HEAD and index by naming its own Git directory.
    #[must_use]
    pub(crate) fn outside_worktree(mut self, paths: &crate::RepoPaths) -> Self {
        if paths.movable_cwd() {
            self.cwd = Some(paths.common_dir.clone());
            let mut option = OsString::from("--git-dir=");
            option.push(&paths.git_dir);
            self.global.push(option);
        }
        self
    }

    #[must_use]
    pub fn pathspec_magic(mut self) -> Self {
        self.prefix = Prefix::Magic;
        self
    }

    /// Child Git commands in user scripts must inherit the user's display and pathspec settings.
    pub(crate) fn user_command(mut self) -> Self {
        self.prefix = Prefix::User;
        self
    }

    /// Pass an option before the subcommand so its name stays available to the process log.
    #[must_use]
    pub fn global(mut self, option: OsString) -> Self {
        self.global.push(option);
        self
    }

    /// Keep patches applicable later by preserving file content, blank context prefixes and gitlinks.
    pub(crate) fn patch_format(mut self) -> Self {
        self.plain_diffs();
        self.global("-c".into())
            .global("diff.suppressBlankEmpty=false".into())
            .global("-c".into())
            .global("diff.submodule=short".into())
    }

    #[must_use]
    pub fn input(mut self, input: Input) -> Self {
        self.input = input;
        self
    }

    /// Sets (`Some`) or removes (`None`) a variable, after ned's own.
    #[must_use]
    pub fn env(mut self, name: impl Into<OsString>, value: Option<OsString>) -> Self {
        self.env.push((name.into(), value));
        self
    }

    /// Keeps at most `bytes` of each output stream.
    #[must_use]
    pub fn limit(mut self, bytes: usize) -> Self {
        self.limit = bytes;
        self
    }

    /// In a session of its own, without a controlling terminal, so `ssh` asks through `SSH_ASKPASS`.
    #[must_use]
    pub fn new_session(mut self) -> Self {
        self.session = Session::New;
        self
    }

    /// Interactive reads have no silence timeout.
    #[must_use]
    pub fn without_silence_limit(mut self) -> Self {
        self.silence_limit = false;
        self
    }

    /// Observe the start and latest output of this invocation, including retries.
    pub fn observe(&self) -> watch::Receiver<Activity> {
        self.activity
            .get_or_init(|| watch::Sender::new(Activity::default()))
            .subscribe()
    }

    /// Subscribe before starting Git so even output beyond the capture limit reaches the log.
    pub fn observe_log(&self, log: Arc<dyn OutputLog>) -> watch::Receiver<Activity> {
        let activity = self
            .activity
            .get_or_init(|| watch::Sender::new(Activity::default()));
        activity.send_modify(|state| state.log = Some(log));
        activity.subscribe()
    }

    pub(crate) fn started(&self, handle: &JobHandle, probe: Option<&'static str>) {
        if let Some(activity) = self.activity.get() {
            activity.send_modify(|state| {
                state.job = Some(handle.clone());
                state.probe = probe;
            });
        }
    }

    pub(crate) fn is_user_command(&self) -> bool {
        matches!(self.prefix, Prefix::User)
    }

    pub(crate) fn sets(&self, name: &str) -> bool {
        self.env.iter().any(|(n, value)| n == name && value.is_some())
    }

    pub(crate) fn plain_diffs(&mut self) {
        args::plain_diffs(&mut self.args);
    }

    pub fn global_options(&self) -> &[OsString] {
        &self.global
    }

    pub fn variables(&self) -> &[(OsString, Option<OsString>)] {
        &self.env
    }

    pub fn classes(&self) -> Classes {
        self.classes
    }

    pub fn moves_worktree(&self) -> bool {
        self.moving.is_some()
    }

    pub fn args(&self) -> &[OsString] {
        &self.args
    }

    pub fn stdin(&self) -> &Input {
        &self.input
    }

    pub fn session(&self) -> Session {
        self.session
    }

    pub fn command(&self) -> String {
        let mut words = Vec::new();
        for arg in &self.args {
            let arg = arg.to_string_lossy();
            if words.len() == 3 || arg == "--" || (!words.is_empty() && !arg.starts_with('-')) {
                break;
            }
            words.push(display::operand(&arg));
        }
        words.join(" ")
    }

    pub fn argv(&self) -> Vec<OsString> {
        let mut argv = match self.prefix {
            Prefix::Literal => args::prefix(self.classes, false),
            Prefix::Magic => args::prefix(self.classes, true),
            Prefix::User => vec!["--no-pager".into()],
        };
        argv.extend(self.global.iter().cloned());
        // Git reapplies a rebase's autostash on completion, cancellation and abort.
        if !self.is_user_command() && self.args.first().is_some_and(|a| a == "rebase") {
            argv.extend(["-c", "stash.index=true"].map(OsString::from));
        }
        argv.extend(self.args.iter().cloned());
        argv
    }

    fn spec(&self, git: &OsStr, cwd: &Path, cancel: CancelToken) -> JobSpec {
        let mut extra_env = args::env(self.classes);
        // LC_ALL overrides LC_MESSAGES. These jobs can report an autostash conflict on success.
        if matches!(
            display::command_args(&self.args)
                .first()
                .and_then(|arg| arg.to_str()),
            Some("rebase" | "merge" | "pull")
        ) {
            extra_env.push(("LC_ALL".into(), None));
        }
        extra_env.extend(self.env.iter().cloned());
        JobSpec {
            program: git.to_owned(),
            args: self.argv(),
            cwd: cwd.to_owned(),
            context: ChildContext::Git,
            extra_env,
            io: JobIo::Pipes {
                stdin: self.input != Input::None,
                stdout: Capture::Stream,
                stderr: Capture::Stream,
            },
            input: match &self.input {
                Input::Bytes(bytes) => Some(bytes.clone()),
                Input::None | Input::Open => None,
            },
            label: display::command_label(&self.args),
            session: if self.session == Session::Group
                && !self.classes.intersects(Classes::NETWORK | Classes::READ)
                && self.args.first().is_some_and(|a| a == "commit")
                && !crate::remote::is_remote(cwd)
            {
                Session::git_commit()
            } else {
                self.session
            },
            owner: if self.classes.is_read() {
                Owner::Feature("git.read")
            } else {
                OWNER
            },
            kill: if self.classes.is_read() {
                KillPolicy::immediate()
            } else {
                KillPolicy::git_write()
            },
            cancel,
            query_on_exit: !self.classes.is_read(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitOutput {
    pub exit: ExitInfo,
    pub stdout: Bytes,
    /// Excludes editor protocol lines.
    pub stderr: Bytes,
    pub truncated: bool,
    pub edit_cancelled: bool,
}

impl GitOutput {
    /// Rejects truncated output even if Git succeeded.
    pub fn complete_stdout(self, command: &str) -> Result<Bytes, GitError> {
        let out = self.checked(command)?;
        if out.truncated {
            return Err(GitError::parse(
                command,
                format!(
                    "output exceeded the capture limit ({} bytes retained)",
                    out.stdout.len()
                ),
            ));
        }
        Ok(out.stdout)
    }

    pub fn success(&self) -> bool {
        self.exit.success()
    }

    pub fn code(&self) -> Option<i32> {
        match self.exit.status {
            ExitStatus::Code(code) => Some(code),
            ExitStatus::Signal(_) | ExitStatus::NotStarted => None,
        }
    }

    pub fn checked(self, command: &str) -> Result<GitOutput, GitError> {
        if self.success() {
            Ok(self)
        } else if self.edit_cancelled {
            Err(GitError::EditCancelled {
                command: command.into(),
                status: self.exit.status,
                stdout: self.stdout,
                stderr: self.stderr,
            })
        } else {
            Err(GitError::Failed {
                command: command.into(),
                status: self.exit.status,
                message: failure_message(&self.stdout, &self.stderr, self.exit.status).into(),
                stdout: self.stdout,
                stderr: self.stderr,
            })
        }
    }
}

pub const DIAGNOSTIC_MAX: usize = 1024;

/// These lines explain the failure before Git prints recovery advice or a summary.
pub fn failure_reason(line: &[u8]) -> bool {
    line.starts_with(b"! [") // Failed ref updates include the reason in parentheses.
        || line.starts_with(b"The previous cherry-pick is now empty")
        || line.starts_with(b"warning: execution failed:")
        || line.starts_with(b"error: Couldn't load public key ")
        || line.starts_with(b"ned: this message needs ")
}

/// Check both streams. Hooks write to stderr, but Git reports an empty commit on stdout.
pub fn failure_message(stdout: &[u8], stderr: &[u8], status: ExitStatus) -> String {
    // Git redraws progress with CR. Decode just the selected segment to avoid processing every redraw.
    let split = |b: &u8| matches!(b, b'\r' | b'\n');
    let backwards = || {
        stderr
            .rsplit(split)
            .chain(stdout.rsplit(split))
            .map(<[u8]>::trim_ascii)
            .filter(|l| !l.is_empty())
    };
    backwards()
        .find(|l| failure_reason(l))
        .or_else(|| {
            let mut errors = backwards().filter(|l| l.starts_with(b"fatal:") || l.starts_with(b"error:"));
            let last = errors.next()?;
            // An am signing error ends with a generic commit failure.
            if last == b"fatal: failed to write commit object" {
                return errors.next().or(Some(last));
            }
            Some(last)
        })
        // Three-way apply follows its diagnostic with a list of unmerged paths.
        .or_else(|| {
            backwards().find(|l| l.starts_with(b"Applied patch to ") && l.ends_with(b" with conflicts."))
        })
        // Older versions of am print the advice on stdout without a hint: prefix.
        .or_else(|| backwards().find(|l| *l == b"Patch is empty."))
        .or_else(|| backwards().find(|l| !l.starts_with(b"hint:")))
        .or_else(|| backwards().next())
        .map_or_else(
            || match status {
                ExitStatus::Code(code) => format!("exited with {code}"),
                ExitStatus::Signal(signal) => format!("killed by signal {signal}"),
                ExitStatus::NotStarted => "did not start".to_owned(),
            },
            |line| ShownText::of(line, DIAGNOSTIC_MAX).0,
        )
}

/// Runs on the job's I/O thread and must return quickly.
pub type Watcher = Observer;

/// GIT_SSH takes a single executable path. Keep it available while Git starts children.
#[derive(Debug)]
struct BatchSsh {
    path: OsString,
    _file: gix::tempfile::Handle<gix::tempfile::handle::Closed>,
}

impl BatchSsh {
    async fn create() -> Result<Self, GitError> {
        tokio::task::spawn_blocking(|| {
            use gix::tempfile::{AutoRemove, ContainingDirectory};
            use std::io::Write as _;
            let mut file = gix::tempfile::new(
                std::env::temp_dir(),
                ContainingDirectory::Exists,
                AutoRemove::Tempfile,
            )?;
            file.write_all(b"#!/bin/sh\nexec ssh -o BatchMode=yes \"$@\"\n")?;
            let path = file.with_mut(|f| f.path().to_owned())?;
            ned_platform::fs::ops::set_permissions(&path, 0o700)?;
            Ok::<_, std::io::Error>(Self {
                path: path.into_os_string(),
                _file: file.close()?,
            })
        })
        .await
        .map_err(|_| GitError::Closed)?
        .map_err(|e| GitError::io(&std::env::temp_dir(), &e))
    }
}

#[derive(Clone, Debug)]
pub struct Runner {
    jobs: Jobs,
    git: OsString,
    cwd: PathBuf,
    versions: Arc<Versions>,
    ssh: Arc<tokio::sync::OnceCell<BatchSsh>>,
    /// Runners for commands outside a repository, such as `clone`, have no guard.
    guard: Option<Arc<Guard>>,
    checkout_jobs: Option<(Arc<RwLock<()>>, tokio::runtime::Handle)>,
    /// A worktree move invalidates the cwd for future jobs, including lock retries.
    pub(crate) retired: CancelToken,
}

impl Runner {
    pub(crate) fn new(jobs: Jobs, git: OsString, cwd: PathBuf, versions: Arc<Versions>) -> Self {
        Self {
            jobs,
            git,
            cwd,
            versions,
            ssh: Arc::default(),
            guard: None,
            checkout_jobs: None,
            retired: CancelToken::detached(),
        }
    }

    pub(crate) fn guarded(
        mut self,
        guard: Guard,
        checkout_jobs: Option<(Arc<RwLock<()>>, tokio::runtime::Handle)>,
    ) -> Self {
        self.guard = Some(Arc::new(guard));
        self.checkout_jobs = checkout_jobs;
        self
    }

    pub(crate) fn moving(&self) -> bool {
        self.checkout_jobs
            .as_ref()
            .is_some_and(|(jobs, _)| jobs.try_read().is_err())
    }

    pub(crate) fn guard(&self) -> Option<&Arc<Guard>> {
        self.guard.as_ref()
    }

    pub(crate) async fn prepare<'a>(
        &self,
        inv: &'a Invocation,
        cancel: &CancelToken,
    ) -> Result<Cow<'a, Invocation>, GitError> {
        if self.retired.is_cancelled() {
            return Err(GitError::Closed);
        }
        match &self.guard {
            Some(guard) => guard.prepare(inv, self, cancel).await,
            None => Ok(Cow::Borrowed(inv)),
        }
    }

    pub(crate) async fn untrusted(&self, cancel: &CancelToken) -> Result<Option<Arc<Programs>>, GitError> {
        match &self.guard {
            Some(guard) => guard.untrusted(self, cancel).await,
            None => Ok(None),
        }
    }

    /// Enter submodules via `.git` as Git does. Otherwise Git silently omits settings
    /// for submodules owned by someone else.
    pub(crate) async fn list_config(
        &self,
        dir: &Path,
        submodule: bool,
        cancel: &CancelToken,
    ) -> Result<Bytes, GitError> {
        let mut inv = Invocation::read(["config", "--list", "--show-scope", "--show-origin", "-z"]);
        if submodule {
            inv = inv.global("--git-dir=.git".into());
        }
        self.ask(&inv, dir, "config --list", cancel).await
    }

    pub(crate) async fn hooks_dir(&self, dir: &Path, cancel: &CancelToken) -> Result<PathBuf, GitError> {
        let inv = Invocation::read(["rev-parse", "--git-path", "hooks"]);
        let out = self.ask(&inv, dir, "rev-parse --git-path", cancel).await?;
        let named = gix::path::from_byte_slice(out.strip_suffix(b"\n").unwrap_or(&out));
        Ok(dir.join(named.map_err(GitError::repository)?))
    }

    /// The guard itself needs this output before it can apply restrictions.
    async fn ask(
        &self,
        inv: &Invocation,
        dir: &Path,
        what: &'static str,
        cancel: &CancelToken,
    ) -> Result<Bytes, GitError> {
        const LIMIT: usize = 4 << 20;
        let git = self.checked_program(None, cancel).await?;
        let (handle, collected) = self
            .start(git.spec(inv, dir, cancel.clone()), LIMIT, None)
            .await?;
        let guard = handle.terminate_on_drop();
        let out = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(GitError::Cancelled),
            out = tokio::time::timeout(PROBE_TIMEOUT, finish(&handle, &collected, Classes::READ)) =>
                out.map_err(|_| GitError::parse(what, "timed out"))??,
        };
        guard.disarm();
        out.complete_stdout(what)
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// Size of the local command, including the program, global options and child environment.
    pub(crate) fn posix_exec_bytes(&self, inv: &Invocation) -> usize {
        let git = self.program(&inv.env);
        let spec = git.spec(inv, &self.cwd, CancelToken::detached());
        self.jobs.posix_exec_bytes(&spec)
    }

    fn program(&self, env: &[(OsString, Option<OsString>)]) -> ProgramKey {
        ProgramKey::new(&self.jobs, &self.cwd, &self.jobs.program(&self.git), env)
    }

    pub(crate) fn cached_version(&self) -> Option<GitVersion> {
        self.versions.cell(&self.program(&[])).get().copied()
    }

    async fn probe(
        &self,
        spec: JobSpec,
        step: &'static str,
        inv: Option<&Invocation>,
        cancel: &CancelToken,
    ) -> Result<GitOutput, GitError> {
        let (handle, collected) = self.start(spec, 4096, None).await?;
        let guard = handle.terminate_on_drop();
        if let Some(inv) = inv {
            inv.started(&handle, Some(step));
        }
        let output = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(GitError::Cancelled),
            result = tokio::time::timeout(PROBE_TIMEOUT, finish(&handle, &collected, Classes::READ)) =>
                result.map_err(|_| GitError::parse(step, "startup check timed out"))??,
        };
        guard.disarm();
        Ok(output)
    }

    async fn program_version(
        &self,
        program: &ProgramKey,
        invocation: Option<&Invocation>,
        cancel: &CancelToken,
    ) -> Result<GitVersion, GitError> {
        let cell = self.versions.cell(program);
        let check = cell.get_or_try_init(|| async {
            // Just --version, so even an old Git can identify itself.
            let inv = Invocation::read(["--version"]);
            let mut spec = program.spec(&inv, &self.cwd, cancel.clone());
            spec.args = inv.args;
            let out = self
                .probe(spec, "git --version", invocation, cancel)
                .await?
                .checked("--version")?;
            GitVersion::parse(&out.stdout).ok_or_else(|| GitError::parse("--version", "no version"))
        });
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(GitError::Cancelled),
            result = tokio::time::timeout(PROBE_TIMEOUT, check) =>
                result.map_err(|_| GitError::parse("--version", "startup check timed out"))?.copied(),
        }
    }

    pub(crate) async fn checked_program(
        &self,
        invocation: Option<&Invocation>,
        cancel: &CancelToken,
    ) -> Result<ProgramKey, GitError> {
        let program = self.program(invocation.map_or(&[], |inv| inv.env.as_slice()));
        let found = self.program_version(&program, invocation, cancel).await?;
        if found.is_supported() {
            Ok(program)
        } else {
            Err(GitError::TooOld { found })
        }
    }

    pub(crate) async fn version(&self) -> Result<GitVersion, GitError> {
        self.program_version(&self.program(&[]), None, &CancelToken::detached())
            .await
    }

    pub(crate) async fn stash_tip(
        &self,
        push: &Invocation,
        cancel: &CancelToken,
    ) -> Result<Option<Bytes>, GitError> {
        let push = &*self.prepare(push, cancel).await?;
        let git = self.checked_program(Some(push), cancel).await?;
        let mut read = Invocation::read(["rev-parse", "-q", "--verify", "refs/stash"]);
        // Probe the same stash the push will update, including its configuration overrides.
        read.global.clone_from(&push.global);
        read.env.clone_from(&push.env);
        let spec = git.spec(&read, &self.cwd, cancel.clone());
        let out = self
            .probe(spec, "git rev-parse -q --verify refs/stash", Some(push), cancel)
            .await?;
        if out.code() == Some(1) {
            return Ok(None);
        }
        out.complete_stdout("rev-parse").map(Some)
    }

    /// Nonzero exits still return output. Use [`GitOutput::checked`] to reject them.
    /// Dropping the future runs the job's kill policy.
    pub async fn run(&self, inv: &Invocation, cancel: CancelToken) -> Result<GitOutput, GitError> {
        self.run_watching(inv, cancel, None).await
    }

    pub async fn run_watching(
        &self,
        inv: &Invocation,
        cancel: CancelToken,
        watcher: Option<Watcher>,
    ) -> Result<GitOutput, GitError> {
        // A refresh joins several reads. Keep each job's probes and lock waits
        // out of the enclosing future so their combined size fits on the worker stack.
        let started = Box::pin(self.start_job(inv, cancel, watcher)).await?;
        let guard = started.handle().terminate_on_drop();
        let output = started.finish().await;
        guard.disarm();
        output
    }

    /// Avoid spawning SSH checks for local reads. Remote hosts manage their own configuration.
    async fn job_spec(
        &self,
        git: &ProgramKey,
        inv: &Invocation,
        cancel: &CancelToken,
    ) -> Result<JobSpec, GitError> {
        let mut spec = git.spec(inv, &self.cwd, cancel.clone());
        if !(inv.classes().contains(Classes::NETWORK)
            || inv.args.first().is_some_and(|arg| arg == "ls-remote"))
            || crate::remote::is_remote(&self.cwd)
            || !self.jobs.needs_git_ssh_check(&spec.extra_env)
        {
            return Ok(spec);
        }

        // Probe with the same Git, environment and `-C` and `-c` overrides as the command.
        let mut probe = Invocation::read(["config", "--get", "core.sshCommand"]);
        probe.global.clone_from(&inv.global);
        probe.env.clone_from(&inv.env);
        let mut args = inv.args.as_slice();
        while let [option, value, rest @ ..] = args {
            if option != "-C" && option != "-c" {
                break;
            }
            probe.global.extend([option.clone(), value.clone()]);
            args = rest;
        }
        let check = git.spec(&probe, &self.cwd, cancel.clone());
        let result = self
            .probe(check, "git config --get core.sshCommand", Some(inv), cancel)
            .await?;
        if result.code() == Some(1) {
            static WARNING: std::sync::Once = std::sync::Once::new();
            WARNING.call_once(|| tracing::warn!("ned's askpass is unavailable. Git will use ssh -o BatchMode=yes to avoid unattended prompts"));
        }
        // Git consults GIT_SSH *after* core.sshCommand in every repository it enters.
        // A parent override says nothing about a nested fetch's effective configuration.
        if result.code() == Some(1) || inv.classes().contains(Classes::SUBMODULES) {
            let ssh = self.ssh.get_or_try_init(BatchSsh::create).await?;
            spec.extra_env.push(("GIT_SSH".into(), Some(ssh.path.clone())));
        }
        Ok(spec)
    }

    /// A streamed query can contact a remote, for example while listing tags.
    pub(crate) async fn stream(
        &self,
        inv: &Invocation,
        sink: Box<dyn OutputSink>,
        cancel: &CancelToken,
    ) -> Result<JobHandle, GitError> {
        let inv = &*self.prepare(inv, cancel).await?;
        let git = self.checked_program(Some(inv), cancel).await?;
        let spec = self.job_spec(&git, inv, cancel).await?;
        let handle = self.launch(spec, sink).await?;
        inv.started(&handle, None);
        Ok(handle)
    }

    pub(crate) async fn start_job(
        &self,
        inv: &Invocation,
        cancel: CancelToken,
        watcher: Option<Watcher>,
    ) -> Result<Started, GitError> {
        let inv = &*self.prepare(inv, &cancel).await?;
        let git = self.checked_program(Some(inv), &cancel).await?;
        let spec = self.job_spec(&git, inv, &cancel).await?;
        if let Some(moving) = &inv.moving {
            moving.acquire(&cancel).await?;
        }
        if self.retired.is_cancelled() {
            return Err(GitError::Closed);
        }
        let watcher = if let Some(activity) = inv.activity.get() {
            let tx = activity.clone();
            let mut watcher = watcher;
            let mut log = activity.borrow().log.clone().map(|log| log.watcher());
            let combined: Watcher = Box::new(move |stream, bytes| {
                if let Some(watcher) = &mut watcher {
                    watcher(stream, bytes);
                }
                if let Some(log) = &mut log {
                    log(stream, bytes);
                }
                tx.send_modify(|state| state.output(bytes));
            });
            Some(combined)
        } else {
            watcher
        };
        let (handle, collected) = self.start(spec, inv.limit, watcher).await?;
        inv.started(&handle, None);
        Ok(Started {
            handle,
            collected,
            classes: inv.classes(),
        })
    }

    /// The caller must prepare the invocation and check the Git program before spawning.
    pub(crate) fn spawn(
        &self,
        git: &ProgramKey,
        inv: &Invocation,
        sink: Box<dyn OutputSink>,
        cancel: CancelToken,
    ) -> JobHandle {
        self.jobs.spawn(git.spec(inv, &self.cwd, cancel), sink)
    }

    /// A dropped read can leave its child running until the supervisor finishes cancellation.
    /// Release the working directory only when the process has actually exited.
    async fn launch(&self, spec: JobSpec, sink: Box<dyn OutputSink>) -> Result<JobHandle, GitError> {
        let Some((jobs, rt)) = &self.checkout_jobs else {
            return Ok(self.jobs.spawn(spec, sink));
        };
        if !spec.cwd.starts_with(&self.cwd) {
            return Ok(self.jobs.spawn(spec, sink));
        }
        let held = tokio::select! {
            biased;
            () = spec.cancel.cancelled() => return Err(GitError::Cancelled),
            () = self.retired.cancelled() => return Err(GitError::Closed),
            held = Arc::clone(jobs).read_owned() => held,
        };
        if self.retired.is_cancelled() {
            return Err(GitError::Closed);
        }
        let handle = self.jobs.spawn(spec, sink);
        let child = handle.clone();
        rt.spawn(async move {
            child.exited().await;
            drop(held);
        });
        Ok(handle)
    }

    async fn start(
        &self,
        spec: JobSpec,
        limit: usize,
        watcher: Option<Watcher>,
    ) -> Result<(JobHandle, Collector), GitError> {
        let collected = Collector::limited(limit);
        let sink = match watcher {
            Some(watcher) => collected.observed(watcher),
            None => collected.sink(),
        };
        let handle = self.launch(spec, sink).await?;
        Ok((handle, collected))
    }
}

#[derive(Debug)]
pub struct Started {
    handle: JobHandle,
    collected: Collector,
    classes: Classes,
}

impl Started {
    pub fn handle(&self) -> &JobHandle {
        &self.handle
    }

    pub async fn finish(self) -> Result<GitOutput, GitError> {
        finish(&self.handle, &self.collected, self.classes).await
    }
}

async fn finish(handle: &JobHandle, collected: &Collector, classes: Classes) -> Result<GitOutput, GitError> {
    handle.started().await.map_err(|err| match err {
        ned_proc::JobError::Cancelled => GitError::Cancelled,
        other => GitError::Job(other),
    })?;
    let exit = handle.exited().await;
    let stopped = handle.was_stopped();
    if classes.is_read() {
        if stopped {
            return Err(GitError::Cancelled);
        }
        if exit.success() && !collected.stdout_ended() {
            return Err(GitError::parse("git", "incomplete output"));
        }
    }
    let collected = collected.finish(exit);
    let (stderr, edit_cancelled) = crate::ops::editor_lines(collected.stderr);
    if stopped {
        return Err(GitError::Stopped {
            locks: None,
            stdout: collected.stdout,
            stderr,
        });
    }
    Ok(GitOutput {
        exit: collected.exit,
        stdout: collected.stdout,
        stderr,
        truncated: collected.truncated,
        edit_cancelled,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_way_apply_reports_conflicts_before_the_path_list() {
        let output = b"Applied patch to 'a' with conflicts.\nU a\n";
        assert_eq!(
            failure_message(b"", output, ExitStatus::Code(1)),
            "Applied patch to 'a' with conflicts."
        );
    }

    #[test]
    fn am_reports_the_signing_error_that_prevented_the_commit() {
        let output = b"error: Couldn't load public key missing\n\nfatal: failed to write commit object\n";
        assert_eq!(
            failure_message(b"", output, ExitStatus::Code(128)),
            "error: Couldn't load public key missing"
        );
    }

    #[test]
    fn empty_mail_reports_the_reason_before_advice() {
        let failed = ExitStatus::Code(128);
        let reason = b"Patch is empty.\n";
        assert_eq!(
            failure_message(reason, b"hint: Disable this message\n", failed),
            "Patch is empty."
        );
        let old =
            b"Patch is empty.\nTo restore the original branch and stop patching, run \"git am --abort\".\n";
        assert_eq!(failure_message(old, b"", failed), "Patch is empty.");
    }

    #[tokio::test]
    async fn a_move_drains_readers_and_keeps_new_jobs_out_until_retirement() {
        let jobs = Arc::new(RwLock::new(()));
        let mut runner = Runner::new(Jobs::null(), "git".into(), "old".into(), Arc::default());
        runner.checkout_jobs = Some((Arc::clone(&jobs), tokio::runtime::Handle::current()));
        let first = jobs.read().await;
        let moving = WorktreeMove::new(Some(Arc::clone(&jobs)));
        let cancel = CancelToken::detached();
        let mut ready = std::pin::pin!(moving.acquire(&cancel));
        assert!(futures_util::poll!(&mut ready).is_pending());
        assert!(runner.moving());

        let status = Invocation::read(["status"]);
        let spec = status.spec(&runner.git, runner.cwd(), cancel.clone());
        let mut later = std::pin::pin!(runner.start(spec, 100, None));
        assert!(futures_util::poll!(&mut later).is_pending());
        drop(first);
        ready.await.unwrap();
        assert!(futures_util::poll!(&mut later).is_pending());
        runner.retired.cancel();
        assert!(matches!(later.await, Err(GitError::Closed)));
    }

    #[tokio::test]
    async fn a_stopped_move_leaves_the_checkout_available() {
        let jobs = Arc::new(RwLock::new(()));
        let first = jobs.read().await;
        let moving = WorktreeMove::new(Some(Arc::clone(&jobs)));
        let cancel = CancelToken::detached();
        let mut waiting = std::pin::pin!(moving.acquire(&cancel));
        assert!(futures_util::poll!(&mut waiting).is_pending());
        cancel.cancel();
        assert!(matches!(waiting.await, Err(GitError::Cancelled)));
        assert!(jobs.try_read().is_ok());
        drop(first);
    }

    #[test]
    fn autostash_messages_override_an_inherited_locale() {
        let env = ned_proc::EnvPolicy::new([("LC_ALL".into(), "fr_FR.UTF-8".into())]);
        for command in ["rebase", "merge", "pull"] {
            let inv = Invocation::new(Classes::WORKTREE, [command, "--autostash"]);
            let spec = inv.spec(OsStr::new("git"), Path::new("."), CancelToken::detached());
            let vars = env.build(spec.context, &spec.extra_env);
            assert!(!vars.iter().any(|(key, _)| key == "LC_ALL"));
            assert!(
                vars.iter()
                    .any(|(key, value)| key == "LC_MESSAGES" && value == "C")
            );
        }
    }

    #[tokio::test]
    async fn a_wrapped_git_preserves_the_version_probe() {
        use ned_platform::test_tools::{GitHook, Scratch, git_wrapper, marked_batch_copy, shell_output};

        let scratch = Scratch::new("wrapped git").unwrap();
        let dir = std::path::absolute(&scratch).unwrap();
        let script = dir.join("probe");
        let log = dir.join("probe.log");
        let wrapped = git_wrapper(&script, GitHook::Before(r#"echo "$#" "$@" > probe.log"#));
        let env = Arc::new(ned_proc::EnvPolicy::from_process());
        let jobs = Jobs::start(tokio::runtime::Handle::current(), Arc::clone(&env)).unwrap();
        let runner = Runner::new(jobs, "git".into(), dir.clone(), Arc::default());
        let cancel = CancelToken::detached();
        let probe = async |program: &OsStr, arg: &'static str| {
            let inv = Invocation::read([arg]);
            let mut spec = inv.spec(program, &dir, cancel.clone());
            spec.args = inv.args;
            let out = runner.probe(spec, arg, None, &cancel).await.unwrap();
            eprintln!("{program:?} {arg}: {out:?}");
            assert!(out.exit.success() && !out.truncated, "{out:?}");
            out
        };
        let direct = probe(OsStr::new("git"), "--version").await;
        assert!(direct.stdout.starts_with(b"git version "), "{direct:?}");
        if ned_platform::RUNNING_ON_WINDOWS {
            let (marked, marker) = marked_batch_copy(&wrapped).unwrap();
            let out = probe(&marked, "--version").await;
            let version = out.stdout.strip_prefix(marker).expect("cmd's own echo");
            assert_eq!(version, direct.stdout.as_ref(), "Git's output after cmd's echo");
            std::fs::remove_file(&log).unwrap();
        }
        let check = async || {
            let out = probe(&wrapped, "--version").await;
            assert_eq!(std::fs::read_to_string(&log).unwrap(), "1 --version\n");
            assert_eq!(out.stdout, direct.stdout);
            assert!(GitVersion::parse(&out.stdout).is_some(), "{out:?}");
            assert_eq!(shell_output(std::str::from_utf8(&out.stderr).unwrap()), "");
        };
        check().await;
        if ned_platform::RUNNING_ON_WINDOWS {
            // The batch file must reach the same Git even without its launcher on PATH.
            let direct = probe(OsStr::new("git"), "--exec-path").await;
            assert!(!direct.stdout.is_empty());
            std::fs::remove_file(&log).unwrap();
            env.set_user_var("PATH", Some(dir.as_os_str().to_owned()));
            check().await;
            assert_eq!(probe(&wrapped, "--exec-path").await.stdout, direct.stdout);
        }
    }

    #[test]
    fn a_job_names_the_full_command_without_url_credentials() {
        let inv = Invocation::new(
            Classes::NETWORK,
            ["submodule", "--quiet", "add", "https://user:password@host/x"],
        );
        let spec = inv.spec(OsStr::new("git"), Path::new("/w"), CancelToken::detached());
        assert_eq!(spec.label, "git submodule --quiet add https://host/x");
        assert_eq!(spec.args, inv.argv());
        assert!(spec.query_on_exit);
    }

    #[tokio::test]
    async fn a_late_cancel_cannot_undo_a_successful_exit() {
        let env = Arc::new(ned_proc::EnvPolicy::new(std::env::vars_os()));
        let jobs = Jobs::start(tokio::runtime::Handle::current(), env).unwrap();
        let runner = Runner::new(jobs, "git".into(), std::env::temp_dir(), Arc::default());
        for classes in [Classes::READ, Classes::REFS] {
            let cancel = CancelToken::detached();
            let inv = Invocation::new(classes, ["--version"]);
            let job = runner.start_job(&inv, cancel.clone(), None).await.unwrap();
            assert!(job.handle().exited().await.success());
            cancel.cancel();
            assert!(job.finish().await.unwrap().success());

            let cancel = CancelToken::detached();
            let inv = Invocation::new(classes, ["--no-such-git-option"]);
            let job = runner.start_job(&inv, cancel.clone(), None).await.unwrap();
            let exit = job.handle().exited().await;
            assert!(!exit.success());
            cancel.cancel();
            let output = job.finish().await.unwrap();
            assert_eq!(output.exit.status, exit.status);
            assert!(String::from_utf8_lossy(&output.stderr).contains("--no-such-git-option"));
        }
    }

    #[tokio::test]
    async fn a_child_still_writing_a_revision_cannot_supply_partial_file_contents() {
        if !ned_platform::test_tools::unix_only("The wrapper leaves a background shell writing stdout.") {
            return;
        }
        let dir = ned_platform::test_tools::Scratch::new("partial revision").unwrap();
        std::fs::write(dir.join("hold"), []).unwrap();
        let env = Arc::new(ned_proc::EnvPolicy::from_process());
        let jobs = Jobs::start(tokio::runtime::Handle::current(), env).unwrap();
        let script = "printf prefix; (while test -f hold; do sleep 0.02; done; printf rest) &";
        let inv = Invocation::read(["-c", script]);
        let mut spec = inv.spec(OsStr::new("sh"), &dir, CancelToken::detached());
        spec.args = inv.args;
        let collector = Collector::limited(1024);
        let job = jobs.spawn(spec, collector.sink());
        let result = finish(&job, &collector, Classes::READ).await;
        assert!(job.exited().await.success());
        let err = result.and_then(|out| out.complete_stdout("show")).unwrap_err();
        assert!(err.to_string().contains("incomplete output"), "{err}");
    }

    #[test]
    fn a_successful_but_truncated_revision_cannot_supply_file_contents() {
        let out = GitOutput {
            exit: ExitInfo {
                status: ExitStatus::Code(0),
                ..ExitInfo::NOT_STARTED
            },
            stdout: Bytes::from_static(b"prefix"),
            stderr: Bytes::new(),
            truncated: true,
            edit_cancelled: false,
        };
        assert!(
            out.complete_stdout("show")
                .unwrap_err()
                .to_string()
                .contains("6 bytes")
        );
    }
}
