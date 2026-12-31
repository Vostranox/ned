// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Host probes and session limits for remote jobs.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::CancelToken;
use parking_lot::Mutex;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::fs::ssh::{Connection, Output, Probe, drop_empty_path_entries};
use crate::remote::process::is_shell;

pub const IDLE_CHECK: Duration = Duration::from_secs(60);

/// Budget OpenSSH's default 10 sessions for 4 file operations, 4 short jobs and 2 long jobs.
/// PTYs and jobs with open input bypass this limit so they don't block each other.
pub const JOB_SESSIONS: usize = 4;

pub const TOOLS: &[&str] = &[
    "git",
    "rg",
    "fd",
    "fdfind",
    "make",
    "rust-analyzer",
    "clangd",
    "gopls",
    "pyright-langserver",
    "pylsp",
    "typescript-language-server",
    "lua-language-server",
    "bash-language-server",
];

/// The `\036` markers isolate the login `PATH` from profile output.
/// Empty `PATH` entries would let a job run tools from its working directory.
const PROBE: &str = concat!(
    "r=$(printf '\\036'); ",
    "p=$(/bin/sh -l -c 'printf \"\\036%s\\036\" \"$PATH\"' </dev/null 2>/dev/null); ",
    "case $p in *\"$r\"*\"$r\"*) p=${p#*\"$r\"}; p=${p%\"$r\"*};; *) p=;; esac; ",
    "[ -n \"$p\" ] && PATH=$p && export PATH; ",
    drop_empty_path_entries!(),
    "a=\" $(locale -a 2>/dev/null | tr '\\n' ' ') \"; l=; ",
    "for c in en_US.utf8 C.utf8 en_US.UTF-8 C.UTF-8; do case $a in *\" $c \"*) l=$c; break;; esac; done; ",
    "printf '%s\\n%s\\n%s\\n%s\\n' \"$PATH\" \"$(uname -n)\" \"$l\" \"${SHELL:-/bin/sh}\"; ",
    "for t do if c=$(command -v \"$t\" 2>/dev/null); then printf '%s=%s\\n' \"$t\" \"$c\"; fi; done"
);

struct Answer {
    path: OsString,
    node: String,
    locale: Option<String>,
    shell: OsString,
    tools: HashMap<String, Option<PathBuf>>,
}

impl Answer {
    fn parse(stdout: &[u8], asked: &[&str]) -> Option<Answer> {
        let text = String::from_utf8_lossy(stdout);
        let mut lines = text.lines();
        let path = OsString::from(lines.next()?);
        let node = lines.next()?.to_owned();
        let locale = Some(lines.next()?.to_owned()).filter(|l| !l.is_empty());
        let shell = OsString::from(lines.next()?);
        let mut tools: HashMap<String, Option<PathBuf>> =
            asked.iter().map(|name| ((*name).to_owned(), None)).collect();
        for line in lines {
            if let Some((name, found)) = line.split_once('=')
                && let Some(slot) = tools.get_mut(name)
            {
                *slot = Some(PathBuf::from(found));
            }
        }
        Some(Answer {
            path,
            node,
            locale,
            shell,
            tools,
        })
    }
}

#[derive(Debug)]
pub struct HostInfo {
    pub home: PathBuf,
    pub system: String,
    pub path: OsString,
    /// `uname -n` for matching OSC 7 reports.
    pub node: String,
    pub locale: Option<String>,
    pub shell: OsString,
    tools: Mutex<HashMap<String, Option<PathBuf>>>,
    checked: Mutex<Option<Instant>>,
    jobs: Arc<Sessions>,
    pub(super) probe: Arc<Probe>,
}

impl HostInfo {
    fn new(probe: Arc<Probe>, answer: Answer, jobs: Arc<Sessions>) -> HostInfo {
        HostInfo {
            home: probe.home.clone(),
            system: probe.system.clone(),
            path: answer.path,
            node: answer.node,
            locale: answer.locale,
            shell: answer.shell,
            tools: Mutex::new(answer.tools),
            checked: Mutex::new(Some(Instant::now())),
            jobs,
            probe,
        }
    }

    /// `None` covers both a miss and a tool never probed.
    pub fn tool(&self, tool: &str) -> Option<PathBuf> {
        self.tools.lock().get(tool).cloned().flatten()
    }

    /// Retry misses so newly installed programs become visible.
    pub async fn find(&self, conn: &Connection, tool: &str) -> io::Result<Option<PathBuf>> {
        if let Some(Some(known)) = self.tools.lock().get(tool) {
            return Ok(Some(known.clone()));
        }
        self.look_again(conn, tool).await
    }

    /// Bypass the host cache when a relative tool name or `PATH` entry depends on `dir`.
    pub async fn installed_in(&self, conn: &Connection, dir: &Path, tool: &str) -> io::Result<bool> {
        let relative = if tool.contains('/') {
            !tool.starts_with('/')
        } else {
            self.path
                .as_encoded_bytes()
                .split(|&b| b == b':')
                .any(|entry| !entry.starts_with(b"/"))
        };
        if !relative {
            return Ok(self.find(conn, tool).await?.is_some());
        }
        let check = if tool.contains('/') {
            r#"if [ -f "$1" ] && [ -x "$1" ]; then printf y; fi"#
        } else {
            r#"if command -v "$1" >/dev/null 2>&1; then printf y; fi"#
        };
        let argv = ["/bin/sh", "-c", check, "sh", tool].map(OsString::from);
        let env = [(OsString::from("PATH"), self.path.clone())];
        let out = conn.exec(&argv, Some(dir), &env).await?;
        Ok(probe_result(conn, out)?.stdout.as_ref() == b"y")
    }

    pub async fn look_again(&self, conn: &Connection, tool: &str) -> io::Result<Option<PathBuf>> {
        let out = run_probe(conn, &[tool]).await?;
        let answer = Answer::parse(&out.stdout, &[tool])
            .ok_or_else(|| io::Error::other(format!("{}: the probe's answer is unreadable", conn.label())))?;
        let found = answer.tools.get(tool).cloned().flatten();
        self.tools.lock().insert(tool.to_owned(), found.clone());
        Ok(found)
    }

    /// A program named `fd` or `fdfind` uses the host's spelling when known, even for a relative path.
    pub fn program(&self, program: &OsStr) -> OsString {
        let path = Path::new(program);
        let Some(mut name) = path.file_name().and_then(OsStr::to_str) else {
            return program.to_owned();
        };
        // A native tool path in the Windows config names the corresponding tool inside WSL or SSH.
        if cfg!(windows)
            && path.is_absolute()
            && path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case(OsStr::new("exe")))
            && let Some(stem) = path.file_stem().and_then(OsStr::to_str)
            && let Some(tool) = TOOLS.iter().find(|tool| tool.eq_ignore_ascii_case(stem))
        {
            name = tool;
        }
        if matches!(name, "fd" | "fdfind")
            && let Some(fd) = fd_name(self)
        {
            return fd.to_owned();
        }
        if !(path.is_absolute() || crate::path::is_posix_absolute(path))
            || !(is_shell(program) || TOOLS.contains(&name))
        {
            return program.to_owned();
        }
        self.tool(name)
            .map_or_else(|| OsString::from(name), PathBuf::into_os_string)
    }

    /// Share one token so preemption cancels queued jobs along with running ones.
    pub fn background(&self, cancel: &CancelToken) -> impl Drop + '_ {
        self.jobs.background(cancel)
    }

    /// One of [`JOB_SESSIONS`], held while a short job runs. At capacity a foreground job preempts
    /// background groups on this connection before waiting for their processes to exit.
    pub async fn session(&self, cancel: &CancelToken) -> Option<OwnedSemaphorePermit> {
        self.jobs.acquire(Some(cancel)).await
    }

    /// Force a check before the next job if SSH failed during the preamble.
    pub fn suspect(&self) {
        *self.checked.lock() = None;
    }

    fn needs_check(&self) -> bool {
        self.checked.lock().is_none_or(|at| at.elapsed() >= IDLE_CHECK)
    }

    fn worked(&self) {
        *self.checked.lock() = Some(Instant::now());
    }
}

#[derive(Debug)]
pub(crate) struct Sessions {
    permits: Arc<Semaphore>,
    background: Mutex<Vec<CancelToken>>,
}

impl Sessions {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            permits: Arc::new(Semaphore::new(limit)),
            background: Mutex::default(),
        }
    }

    pub(crate) fn background(&self, cancel: &CancelToken) -> impl Drop + '_ {
        struct Group<'a>(&'a Sessions, CancelToken);
        impl Drop for Group<'_> {
            fn drop(&mut self) {
                let mut groups = self.0.background.lock();
                if let Some(at) = groups.iter().position(|token| token.same(&self.1)) {
                    groups.swap_remove(at);
                }
            }
        }
        self.background.lock().push(cancel.clone());
        Group(self, cancel.clone())
    }

    pub(crate) async fn acquire(&self, cancel: Option<&CancelToken>) -> Option<OwnedSemaphorePermit> {
        // Enter the FIFO before signalling. A group starting over cannot claim our place.
        let mut session = std::pin::pin!(Arc::clone(&self.permits).acquire_owned());
        if let std::task::Poll::Ready(result) = futures_util::poll!(&mut session) {
            return result.ok();
        }
        {
            let groups = self.background.lock();
            if !cancel.is_some_and(|c| c.is_cancelled() || groups.iter().any(|token| token.same(c))) {
                for token in groups.iter() {
                    token.cancel();
                }
            }
        }
        session.await.ok()
    }
}

async fn run_probe(conn: &Connection, tools: &[&str]) -> io::Result<Output> {
    let mut argv: Vec<OsString> = ["/bin/sh", "-c", PROBE, "sh"].map(OsString::from).into();
    argv.extend(tools.iter().map(OsString::from));
    probe_result(conn, conn.exec(&argv, None, &[]).await?)
}

fn probe_result(conn: &Connection, out: Output) -> io::Result<Output> {
    if !out.success() {
        let why = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(io::Error::other(format!(
            "{}: the probe failed: {why}",
            conn.label()
        )));
    }
    Ok(out)
}

/// Session limits belong to the connection. Host facts belong to a single opening.
pub(crate) struct Cache {
    loading: tokio::sync::Mutex<()>,
    current: Mutex<Option<Arc<HostInfo>>>,
    jobs: Arc<Sessions>,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            loading: tokio::sync::Mutex::new(()),
            current: Mutex::default(),
            jobs: Arc::new(Sessions::new(JOB_SESSIONS)),
        }
    }
}

/// Concurrent callers share a probe. A failed probe is retried on the next call.
pub async fn info(conn: &Arc<Connection>) -> io::Result<Arc<HostInfo>> {
    let _turn = conn.host.loading.lock().await;
    loop {
        let probe = conn.open().await?;
        if let Some(info) = known(conn) {
            return Ok(info);
        }
        let out = run_probe(conn, TOOLS).await?;
        if !conn.probe().is_some_and(|now| Arc::ptr_eq(&now, &probe)) {
            continue;
        }
        let answer = Answer::parse(&out.stdout, TOOLS)
            .ok_or_else(|| io::Error::other(format!("{}: the probe's answer is unreadable", conn.label())))?;
        let info = Arc::new(HostInfo::new(probe, answer, Arc::clone(&conn.host.jobs)));
        *conn.host.current.lock() = Some(Arc::clone(&info));
        return Ok(info);
    }
}

/// Gets [`info`] and prepares the connection for a batch job that cannot ask for a password.
/// Check idle or suspect connections while reconnection can still prompt.
pub async fn ready(conn: &Arc<Connection>) -> io::Result<Arc<HostInfo>> {
    let mut facts = info(conn).await?;
    if facts.needs_check() {
        let out = conn.exec(&[OsString::from("true")], None, &[]).await?;
        if !out.success() {
            return Err(io::Error::other(format!(
                "{}: connection check failed ({:?}): {}",
                conn.label(),
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        facts = info(conn).await?;
    }
    facts.worked();
    Ok(facts)
}

pub fn known(conn: &Arc<Connection>) -> Option<Arc<HostInfo>> {
    let probe = conn.probe()?;
    conn.host
        .current
        .lock()
        .as_ref()
        .filter(|info| Arc::ptr_eq(&probe, &info.probe))
        .cloned()
}

pub fn node_of(prefix: &str) -> Option<String> {
    let (conn, _) = crate::remote::connection_of(Path::new(&format!("{prefix}/")))?;
    known(&conn).map(|info| info.node.clone())
}

pub fn forget(conn: &Arc<Connection>) {
    conn.host.current.lock().take();
}

pub fn fd_name(info: &HostInfo) -> Option<&'static OsStr> {
    if info.tool("fd").is_some() {
        Some(OsStr::new("fd"))
    } else {
        info.tool("fdfind").map(|_| OsStr::new("fdfind"))
    }
}
