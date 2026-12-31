// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;

use ned_base::{BufferId, CallerId, CancelToken, SessionId, TaskId, UnitId};
use ned_platform::pty::PtySize;
use tokio_util::bytes::Bytes;

use crate::kill::KillPolicy;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChildContext {
    Term,
    Agent,
    Compile,
    /// A helper job: formatter, checker, async shell command.
    Job,
    Git,
    Lsp,
    /// A sign-in program the user runs in a terminal (an agent's login): a real terminal, without the
    /// exports of terminals and agents (the IDE port, the plugin folders).
    Login,
    /// An external application can outlive ned, so it skips ned's context exports.
    External,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Capture {
    Discard,
    Collect {
        /// The byte limit; output past it is dropped and reported as truncated.
        limit: usize,
    },
    Stream,
    MergeIntoStdout,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PtyProfile {
    #[default]
    Dumb,
    Xterm256,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JobIo {
    Pipes {
        /// False connects stdin to the null device.
        stdin: bool,
        stdout: Capture,
        stderr: Capture,
    },
    Pty {
        size: PtySize,
        profile: PtyProfile,
    },
}

/// On Unix, `Group` allows `posix_spawn`. Use `New` for pipe jobs that may prompt for credentials.
/// PTY jobs always use `New`.
pub use ned_platform::proc::Session;

/// Killing the owner kills its jobs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Owner {
    Buffer(BufferId),
    Feature(&'static str),
    /// A load unit (rolled back with it).
    Unit(UnitId),
    Api(CallerId),
    Task(TaskId),
    Session(SessionId),
    Editor,
}

/// `Debug` omits environment values, remote arguments that may carry them and labels that repeat them.
#[derive(Clone)]
pub struct JobSpec {
    /// The program, looked up in the child's `PATH`.
    pub program: OsString,
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
    pub context: ChildContext,
    /// Extra variables set (`Some`) or removed (`None`) after the context's exports.
    pub extra_env: Vec<(OsString, Option<OsString>)>,
    pub io: JobIo,
    /// For piped stdin, write this and close at startup so the job can use a remote relay.
    /// `None` leaves input to `JobHandle::write`.
    pub input: Option<Bytes>,
    pub label: String,
    pub session: Session,
    pub owner: Owner,
    pub kill: KillPolicy,
    /// Cancelling it runs the kill policy.
    pub cancel: CancelToken,
    pub query_on_exit: bool,
}

impl fmt::Debug for JobSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JobSpec")
            .field("program", &self.program)
            .field("arg_count", &self.args.len())
            .field("cwd", &self.cwd)
            .field("context", &self.context)
            .field("extra_env", &EnvNames(&self.extra_env))
            .field("io", &self.io)
            .field("input", &self.input.as_ref().map(Bytes::len))
            .field("session", &self.session)
            .field("owner", &self.owner)
            .field("kill", &self.kill)
            .field("cancel", &self.cancel)
            .field("query_on_exit", &self.query_on_exit)
            .finish_non_exhaustive()
    }
}

struct EnvNames<'a>(&'a [(OsString, Option<OsString>)]);

impl fmt::Debug for EnvNames<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted = |value: &Option<OsString>| if value.is_some() { "<set>" } else { "<removed>" };
        f.debug_map()
            .entries(self.0.iter().map(|(name, value)| (name, redacted(value))))
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_never_shows_environment_values() {
        let spec = JobSpec {
            program: OsString::from("make"),
            args: vec![OsString::from("-k"), OsString::from("PASSWORD=hunter3")],
            cwd: PathBuf::from("/src"),
            context: ChildContext::Compile,
            extra_env: vec![
                (OsString::from("API_TOKEN"), Some(OsString::from("hunter2"))),
                (OsString::from("PAGER"), None),
            ],
            io: JobIo::Pipes {
                stdin: false,
                stdout: Capture::Stream,
                stderr: Capture::MergeIntoStdout,
            },
            input: None,
            label: "make -k PASSWORD=hunter3".into(),
            session: Session::Group,
            owner: Owner::Editor,
            kill: KillPolicy::compile(),
            cancel: CancelToken::detached(),
            query_on_exit: true,
        };
        let shown = format!("{spec:?}");
        assert!(
            shown.contains(r#"{"API_TOKEN": "<set>", "PAGER": "<removed>"}"#),
            "{shown}"
        );
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(
            !shown.contains("hunter3"),
            "the label repeats the arguments: {shown}"
        );
    }
}
