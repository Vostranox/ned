// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Drive an external terminal through one helper program per action.
//! `{dir}` is quoted for the receiving shell even though the helper gets separate arguments.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use ned_base::{BufferId, CancelToken, ViewId};
use ned_core::option::{OptType, OptValue, opt};
use ned_core::shell::ShellKind;
use ned_core::value::Value;
use ned_core::{AsyncCx, CmdError, CmdResult, Editor};
use ned_platform::remote::names;
use ned_proc::{
    Capture, ChildContext, Collector, ExitStatus, JobError, JobIo, JobSpec, KillPolicy, OutputStream, Owner,
    Session,
};
use parking_lot::Mutex;
use tokio_util::bytes::Bytes;

ned_core::declare_options! {
    /// The programs that drive a terminal outside ned (a tmux or herdr pane), one argv per action of
    /// the terminal commands: `send` gets the command line on its standard input and runs it, `cd`
    /// changes to `{dir}` (quoted for the shell), `screen` and `history` print the visible screen and
    /// the whole history, `cwd` prints the directory (anything but a local path: on another host). The
    /// words are arguments, not a shell line; `terminal.target = "external"` uses them.
    pub EXTERNAL: External = "terminal.external", default External::default(), scopes GLOBAL | PROJECT,
        example External::tmux("quake:dev");
    /// Where the terminal commands act (`terminal.send_region`, `terminal.cd`, the captures,
    /// `terminal.dir`): `ned`, ned's own terminal (`terminal.default_target`), or `external`, the
    /// one `terminal.external` drives. A raw prefix (`\[prefix.universal]`) asks, offering both.
    pub TARGET: Arc<str> = "terminal.target", default Arc::from(NED), scopes GLOBAL | PROJECT,
        type OptType::Enum(Arc::from([Arc::from(NED), Arc::from(EXTERNAL_TARGET)])),
        example Arc::from(EXTERNAL_TARGET);
    /// The seconds a program of `terminal.external` may run before it is stopped (a pane that does not
    /// answer, a tmux server that hangs).
    pub TIMEOUT: u32 = "terminal.external_timeout", default 10, scopes GLOBAL | PROJECT,
        type OptType::Int { min: 1, max: 3600 }, example 30;
}

const NED: &str = "ned";

pub(crate) const EXTERNAL_TARGET: &str = "external";

/// For ssh and mosh, report the pane title with `ssh:` because tmux only knows the local directory.
const TMUX_CWD: &str = "#{?#{||:#{==:#{pane_current_command},ssh},#{==:#{pane_current_command},mosh-client}},\
                        ssh:#{pane_title},#{pane_current_path}}";

const OUTPUT_LIMIT: usize = 64 << 20;

const STDERR_LIMIT: usize = 16 << 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Action {
    Send,
    Cd,
    Screen,
    History,
    Cwd,
}

impl Action {
    const ALL: [Action; 5] = [
        Action::Send,
        Action::Cd,
        Action::Screen,
        Action::History,
        Action::Cwd,
    ];

    fn key(self) -> &'static str {
        match self {
            Action::Send => "send",
            Action::Cd => "cd",
            Action::Screen => "screen",
            Action::History => "history",
            Action::Cwd => "cwd",
        }
    }
}

/// `Action` indexes this array directly. Keep the tmux defaults in enum order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct External([Option<Arc<[Arc<str>]>>; 5]);

impl External {
    fn tmux(pane: &str) -> External {
        let words = |words: &[&str]| Some(words.iter().map(|w| Arc::from(*w)).collect());
        External([
            words(&[
                "tmux",
                "load-buffer",
                "-b",
                "ned",
                "-",
                ";",
                "paste-buffer",
                "-b",
                "ned",
                "-d",
                "-p",
                "-t",
                pane,
                ";",
                "send-keys",
                "-t",
                pane,
                "Enter",
            ]),
            words(&[
                "tmux",
                "send-keys",
                "-t",
                pane,
                "-l",
                "cd {dir}",
                ";",
                "send-keys",
                "-t",
                pane,
                "Enter",
            ]),
            words(&["tmux", "capture-pane", "-p", "-t", pane]),
            words(&["tmux", "capture-pane", "-p", "-S", "-", "-t", pane]),
            words(&["tmux", "display", "-p", "-t", pane, TMUX_CWD]),
        ])
    }

    fn argv(&self, action: Action) -> Option<&[Arc<str>]> {
        self.0[action as usize].as_deref()
    }

    fn is_set(&self) -> bool {
        self.0.iter().any(Option::is_some)
    }
}

impl OptValue for External {
    fn from_value(v: &Value) -> Option<Self> {
        let Value::Map(map) = v else {
            return matches!(v, Value::List(items) if items.is_empty()).then(Self::default);
        };
        let mut external = External::default();
        for (key, words) in map.iter() {
            let action = Action::ALL.into_iter().find(|a| a.key() == &**key)?;
            let Value::List(words) = words else {
                return None;
            };
            let words: Arc<[Arc<str>]> = words
                .iter()
                .map(|w| w.as_str().map(Arc::from))
                .collect::<Option<_>>()?;
            if words.is_empty() {
                return None;
            }
            external.0[action as usize] = Some(words);
        }
        Some(external)
    }

    fn to_value(&self) -> Value {
        let map: BTreeMap<Arc<str>, Value> = Action::ALL
            .into_iter()
            .filter_map(|action| {
                let words = self.argv(action)?;
                let list = words.iter().map(|w| Value::Str(Arc::clone(w))).collect();
                Some((Arc::from(action.key()), Value::List(list)))
            })
            .collect();
        Value::Map(Rc::new(map))
    }

    fn opt_type() -> OptType {
        let words = OptType::Optional(Box::new(OptType::List(Box::new(OptType::Str))));
        OptType::Record(
            Action::ALL
                .into_iter()
                .map(|a| (Arc::from(a.key()), words.clone()))
                .collect(),
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Outside {
    programs: External,
    limit: Duration,
}

pub(crate) fn configured(ed: &Editor, view: ViewId) -> Option<Outside> {
    let b = ed.views.get(view).map(|v| v.buffer).unwrap_or_default();
    let programs = Some(opt(ed, EXTERNAL, b, view)).filter(External::is_set)?;
    let limit = Duration::from_secs(u64::from(opt(ed, TIMEOUT, b, view)));
    Some(Outside { programs, limit })
}

pub(crate) fn targeted(ed: &Editor, view: ViewId) -> bool {
    let b: BufferId = ed.views.get(view).map(|v| v.buffer).unwrap_or_default();
    &*opt(ed, TARGET, b, view) == EXTERNAL_TARGET
}

fn words(template: &[Arc<str>], dir: &Path) -> Vec<OsString> {
    let quoted = ShellKind::Posix.quote(&dir.to_string_lossy());
    template
        .iter()
        .map(|word| OsString::from(word.replace("{dir}", &quoted)))
        .collect()
}

/// A failed start explains a closed input queue. Once started, the helper must have accepted
/// the requested input even if it can exit successfully without reading anything.
fn check_input<T>(
    started: Result<(), JobError>,
    sent: Result<T, JobError>,
    cancel: &CancelToken,
) -> Result<T, JobError> {
    started?;
    cancel.check().map_err(|_| JobError::Cancelled)?;
    sent
}

/// A helper can print its diagnosis after a long log. Keep the last bytes across pipe reads.
#[derive(Default)]
struct StderrTail {
    bytes: VecDeque<u8>,
    truncated: bool,
}

impl StderrTail {
    fn push(&mut self, bytes: &[u8]) {
        self.truncated |= self.bytes.len() + bytes.len() > STDERR_LIMIT;
        let keep = STDERR_LIMIT.saturating_sub(bytes.len());
        self.bytes.drain(..self.bytes.len().saturating_sub(keep));
        self.bytes
            .extend(&bytes[bytes.len().saturating_sub(STDERR_LIMIT)..]);
    }

    fn reason(&mut self, status: ExitStatus) -> String {
        let said = String::from_utf8_lossy(self.bytes.make_contiguous());
        let mut reason = said.trim().lines().next_back().map_or_else(
            || match status {
                ExitStatus::Code(code) => format!("exit {code}"),
                ExitStatus::Signal(signal) => format!("signal {signal}"),
                ExitStatus::NotStarted => String::from("it did not start"),
            },
            str::to_owned,
        );
        if self.truncated {
            reason.push_str(" (truncated)");
        }
        reason
    }
}

async fn run(
    core: &AsyncCx,
    outside: &Outside,
    action: Action,
    (dir, target): (&Path, Option<&Path>),
    input: Option<String>,
    cancel: &CancelToken,
) -> Result<String, CmdError> {
    let name = action.key();
    let template = outside
        .programs
        .argv(action)
        .ok_or_else(|| CmdError::user(format!("terminal.external has no {name} command")))?;
    let mut argv = words(template, target.unwrap_or(dir)).into_iter();
    let program = argv.next().unwrap_or_default();
    let jobs = core.services().jobs.clone();
    let spec = JobSpec {
        program: jobs.program(&program),
        args: argv.collect(),
        cwd: if dir.is_absolute() {
            dir.to_path_buf()
        } else {
            PathBuf::from("/")
        },
        context: ChildContext::Job,
        extra_env: Vec::new(),
        io: JobIo::Pipes {
            stdin: input.is_some(),
            stdout: Capture::Collect {
                limit: OUTPUT_LIMIT + 1,
            },
            stderr: Capture::Stream,
        },
        input: None,
        label: format!("terminal.external {name}"),
        session: Session::New,
        owner: Owner::Feature("terminal"),
        kill: KillPolicy::immediate(),
        cancel: cancel.clone(),
        query_on_exit: false,
    };
    let failed = |err: &dyn std::fmt::Display| CmdError::user(format!("terminal.external's {name}: {err}"));
    let collector = Collector::new(&spec.io);
    let stderr = Arc::new(Mutex::new(StderrTail::default()));
    let tail = Arc::clone(&stderr);
    let sink = collector.observed(Box::new(move |stream, bytes| {
        if stream == OutputStream::Stderr {
            tail.lock().push(bytes);
        }
    }));
    let handle = jobs.spawn(spec, sink);
    let write = input
        .map(|text| handle.write_confirmed(Bytes::from(text.into_bytes())))
        .transpose();
    handle.close_stdin();
    let guard = handle.terminate_on_drop();
    let receipt = match check_input(handle.started().await.map(|_| ()), write, cancel) {
        Ok(receipt) => receipt,
        Err(JobError::Cancelled) => return Err(CmdError::Cancelled),
        Err(err) => return Err(failed(&err)),
    };
    // An I/O bound, on tokio's real clock: the editor's clock may be a test's.
    let finished = async {
        let exit = handle.exited().await;
        let delivered = match receipt {
            Some(receipt) => receipt.await.is_ok(),
            None => true,
        };
        (exit, delivered)
    };
    let Ok((exit, delivered)) = tokio::time::timeout(outside.limit, finished).await else {
        // Dropping the guard stops it.
        return Err(failed(&format!("no answer in {} s", outside.limit.as_secs())));
    };
    guard.disarm();
    cancel.check()?;
    let finished = collector.finish(exit);
    if finished.exit.status != ExitStatus::Code(0) {
        let reason = stderr.lock().reason(finished.exit.status);
        return Err(CmdError::user(format!(
            "terminal.external's {name} failed: {reason}"
        )));
    }
    if !delivered {
        return Err(failed(&JobError::Exited));
    }
    if finished.stdout.len() > OUTPUT_LIMIT
        && matches!(action, Action::Screen | Action::History | Action::Cwd)
    {
        return Err(failed(&"output exceeds the capture limit"));
    }
    Ok(String::from_utf8_lossy(&finished.stdout).into_owned())
}

pub(crate) async fn send(
    core: &AsyncCx,
    outside: &Outside,
    dir: &Path,
    line: String,
    cancel: &CancelToken,
) -> CmdResult {
    run(core, outside, Action::Send, (dir, None), Some(line), cancel)
        .await
        .map(drop)
}

pub(crate) async fn cd(
    core: &AsyncCx,
    outside: &Outside,
    dir: &Path,
    target: &Path,
    cancel: &CancelToken,
) -> CmdResult {
    crate::remote::typeable(target)?;
    run(core, outside, Action::Cd, (dir, Some(target)), None, cancel)
        .await
        .map(drop)
}

pub(crate) async fn capture(
    core: &AsyncCx,
    outside: &Outside,
    history: bool,
    dir: &Path,
    cancel: &CancelToken,
) -> Result<String, CmdError> {
    let action = if history { Action::History } else { Action::Screen };
    run(core, outside, action, (dir, None), None, cancel).await
}

fn local_dir(printed: &str) -> Option<PathBuf> {
    let line = printed.lines().next()?.trim_end_matches('\r');
    ned_vt::parse_cwd(line, ned_platform::host_name()).filter(|dir| dir.is_absolute())
}

pub(crate) async fn directory(
    core: &AsyncCx,
    outside: &Outside,
    dir: &Path,
    cancel: &CancelToken,
) -> Result<PathBuf, CmdError> {
    let printed = run(core, outside, Action::Cwd, (dir, None), None, cancel).await?;
    let local = local_dir(&printed).filter(|found| names::stays_on_host(found, dir));
    local.ok_or_else(|| {
        let shown = printed.lines().next().unwrap_or_default().trim();
        CmdError::user(format!("The terminal's directory is not on this host: {shown}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_elsewhere_is_not_local() {
        // A path needs a drive to be absolute on Windows.
        let root = if ned_platform::RUNNING_ON_WINDOWS {
            "C:"
        } else {
            ""
        };
        assert_eq!(
            local_dir(&format!("{root}/home/me\n")),
            Some(PathBuf::from(format!("{root}/home/me")))
        );
        assert_eq!(
            local_dir(&format!(
                "file://localhost{}/srv/a%20b\n",
                if root.is_empty() { "" } else { "/C:" }
            )),
            Some(PathBuf::from(format!("{root}/srv/a b")))
        );
        assert_eq!(local_dir("file://build-host-elsewhere/srv\n"), None);
        assert_eq!(local_dir("ssh:build\n"), None);
        assert_eq!(local_dir(""), None);
    }
}
