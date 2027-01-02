// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Remote files over SSH and WSL, with one connection per hop chain (`/ssh:gate|ssh:inner:/srv`).
//! Pass scripts through [`login_line`] so different login shells interpret them alike.
//! Standard input carries only data. Never retry after [`SENTINEL`] because the command may have run.

use super::remote_attributes::{self as attributes, FileTools, PROBE, Query, Record, Reply};
pub use super::remote_attributes::{AttributeSource, Probe};

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use futures_util::FutureExt as _;
use futures_util::future::BoxFuture;
use ned_base::CancelToken;
use parking_lot::{Mutex, RwLock};
use tokio::sync::oneshot;

use super::atomic::Astray;
use super::save_copies;
use super::transfer::{Approved, approve, claimed_unchanged, move_stat, restore_move};
use super::vfs::{
    Attributes, Bytes, ChangedOnDisk, Copied, CopyOpts, DirChildren, DirEntry, EntryId, Expect, FileKind,
    How, OwnerNames, RemoveOpts, Revision, SaveRequest, SavedFile, SeekRead, Stat, Vfs, changed_meanwhile,
    limit_head, too_large,
};
use crate::proc::{ProcessExit, Session, SpawnCommand};
use crate::remote::host::Sessions;
use crate::remote::names::{host_path_of_bytes, is_unnameable_in};
use crate::remote::relay::Streamed;

pub const SSH: &str = "ssh";

/// Ignore login shell greetings before this marker.
pub const SENTINEL: &[u8] = b"\x1ened\x1e";

/// How long OpenSSH keeps an idle master after the last session ends.
pub const PERSIST: Duration = Duration::from_secs(600);

/// Leave room for remote processes within OpenSSH's default `MaxSessions` of ten.
pub const SESSIONS: usize = 4;

tokio::task_local! {
    static BACKGROUND_READ: CancelToken;
}

tokio::task_local! {
    static POLLING: ();
}

/// Automatic file checks, including any follow-up reads, must never start a host.
pub async fn poll_files<F: Future>(read: F) -> F::Output {
    POLLING.scope((), read).await
}

pub fn polling() -> bool {
    POLLING.try_with(|()| ()).is_ok()
}

/// Run a cancellable read whose file sessions may yield to foreground operations.
/// The caller must drop the read when its token is cancelled.
pub async fn background_read<F: Future>(cancel: &CancelToken, read: F) -> F::Output {
    BACKGROUND_READ.scope(cancel.clone(), read).await
}

/// Windows OpenSSH lacks master connections. Program hops such as WSL still work.
const SSH_RUNS: bool = cfg!(unix);

/// A background master may keep stderr open after `ssh` exits.
const DRAIN_GRACE: Duration = Duration::from_millis(50);

const STDERR_LIMIT: usize = 64 << 10;

/// Reuse an opening failure so follow-up requests from the same listing do not prompt again.
pub const RETRY_GAP: Duration = Duration::from_secs(2);

/// SSH reports connection and authentication failures with this status. A command can return it too.
const SSH_FAILED: i32 = 255;

/// The host refused a stale command before printing its sentinel.
const SESSION_CHANGED: &str = "ned: the remote session changed";

/// The longest directory of the masters' sockets: a Unix socket's path holds 104 bytes on the strictest
/// system. Allow for `/`, the 32 hex digits and OpenSSH's 17-character temporary suffix.
const CONTROL_DIR_ROOM: usize = 104 - 1 - 32 - 17;

/// One hop of a remote name: `METHOD:[USER@]HOST[#PORT]`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Hop {
    method: Arc<str>,
    user: Option<Arc<str>>,
    host: Arc<str>,
    port: Option<u16>,
}

impl Hop {
    pub fn new(method: &str, user: Option<&str>, host: &str, port: Option<u16>) -> Hop {
        Hop {
            method: Arc::from(method),
            user: user.map(Arc::from),
            host: Arc::from(host),
            port,
        }
    }

    pub fn method(&self) -> &str {
        &self.method
    }

    pub fn user(&self) -> Option<&str> {
        self.user.as_deref()
    }

    /// The host (an IPv6 address without its brackets).
    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn port(&self) -> Option<u16> {
        self.port
    }

    /// `None` means the login user.
    pub fn effective_user(&self) -> Option<&str> {
        self.user()
            .or_else(|| method(&self.method).and_then(|m| m.default_user))
    }

    pub fn label(&self) -> String {
        match &self.user {
            Some(user) => format!("{user}@{}", self.host),
            None => self.host.to_string(),
        }
    }

    fn write(&self, out: &mut String) {
        out.push_str(&self.method);
        out.push(':');
        self.write_user_host(out);
        if let Some(port) = self.port {
            let _ = write!(out, "#{port}");
        }
    }

    fn write_user_host(&self, out: &mut String) {
        if let Some(user) = &self.user {
            out.push_str(user);
            out.push('@');
        }
        if self.host.contains(':') {
            let _ = write!(out, "[{}]", self.host);
        } else {
            out.push_str(&self.host);
        }
    }
}

fn hop_parts(text: &str) -> Option<(Option<&str>, &str, Option<u16>)> {
    let (user, rest) = match text.rsplit_once('@') {
        Some((user, rest)) if !user.is_empty() => (Some(user), rest),
        Some(_) => return None,
        None => (None, text),
    };
    let (host, port) = match rest.rsplit_once('#') {
        Some((host, port)) => (host, Some(port.parse::<u16>().ok()?)),
        None => (rest, None),
    };
    let host = match host.strip_prefix('[') {
        Some(inner) => inner.strip_suffix(']')?,
        None => host,
    };
    Some((user, host, port))
}

/// Jump hosts and `%h` expansions can reach a shell command line even from a displayed path.
/// Reject shell syntax and leading `-` here because older OpenSSH clients may accept them.
pub fn is_ssh_host(host: &str) -> bool {
    let address = host.contains(':');
    !host.is_empty()
        && !host.starts_with('-')
        && host
            .chars()
            .all(|c| name_char(c) || (address && matches!(c, ':' | '%')))
}

/// Jump users enter a shell command. The final user has a separate argument, allowing `DOMAIN\user`.
fn is_ssh_user(user: &str, jump: bool) -> bool {
    const REFUSED: &str = "'`\"$;&<>|(){}[]/";
    !user.starts_with('-')
        && !user.ends_with('\\')
        && user.chars().all(|c| {
            if jump {
                name_char(c) || c == '@'
            } else {
                !c.is_whitespace() && !c.is_control() && !REFUSED.contains(c)
            }
        })
}

fn name_char(c: char) -> bool {
    if c.is_ascii() {
        c.is_ascii_alphanumeric() || "._-+".contains(c)
    } else {
        !c.is_whitespace() && !c.is_control()
    }
}

/// A chain starts with one or more SSH hops or one local program, followed by optional wrappers.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RemoteName {
    hops: Arc<[Hop]>,
    path: PathBuf,
}

impl RemoteName {
    /// Malformed names and unregistered methods count as local paths.
    pub fn parse(path: &Path) -> Option<RemoteName> {
        let bytes = path.as_os_str().as_encoded_bytes();
        let mut hops = Vec::new();
        let at = scan_hops(bytes, |method, user, host, port| {
            hops.push(Hop::new(method, user, host, port));
        })?;
        Some(RemoteName {
            hops: hops.into(),
            path: path_of_bytes(&bytes[at..]),
        })
    }

    /// Use for host operations. On Windows a backslash in a remote filename could select another file.
    pub fn operand(path: &Path) -> io::Result<RemoteName> {
        let invalid =
            |why: &str| io::Error::new(io::ErrorKind::InvalidInput, format!("{} {why}", path.display()));
        let name = RemoteName::parse(path).ok_or_else(|| invalid("is no remote name"))?;
        if is_unnameable_in(name.path(), crate::path::Style::HOST) {
            return Err(invalid(
                "holds a backslash in a name, which ned cannot use on Windows",
            ));
        }
        Ok(name)
    }

    pub fn hops(&self) -> &[Hop] {
        &self.hops
    }

    pub fn last_hop(&self) -> &Hop {
        // `parse` makes a name of one hop at least, and `with_path` keeps its hops.
        &self.hops[self.hops.len() - 1]
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn key(&self) -> ConnectionKey {
        ConnectionKey(Arc::clone(&self.hops))
    }

    /// Includes the final colon, as in `/ssh:user@host#port:`.
    pub fn prefix(&self) -> String {
        prefix_of(&self.hops)
    }

    pub fn to_path(&self) -> PathBuf {
        join_prefix(&self.prefix(), &self.path)
    }

    pub fn with_path(&self, path: &Path) -> RemoteName {
        RemoteName {
            hops: Arc::clone(&self.hops),
            path: path.to_path_buf(),
        }
    }

    /// Relative paths resolve under the host's home. An empty path means root because `Path`
    /// treats `/ssh:h:` and `/ssh:h:/` as equal.
    pub fn host_path(&self, home: &Path) -> PathBuf {
        let bytes = self.path.as_os_str().as_encoded_bytes();
        if bytes.is_empty() {
            return PathBuf::from("/");
        }
        if bytes == b"~" {
            return home.to_path_buf();
        }
        if let Some(rest) = bytes.strip_prefix(b"~/") {
            return host_join(home, &path_of_bytes(rest));
        }
        if crate::path::is_posix_absolute(&self.path) {
            return self.path.clone();
        }
        host_join(home, &self.path)
    }
}

pub fn is_remote(path: &Path) -> bool {
    scan_hops(path.as_os_str().as_encoded_bytes(), |_, _, _, _| {}).is_some()
}

/// Local paths share a host. Remote paths must name the same connection.
pub fn same_host(a: &Path, b: &Path) -> bool {
    RemoteName::parse(a).map(|name| name.key()) == RemoteName::parse(b).map(|name| name.key())
}

/// Byte offset of the host path, just after the final hop's `:`.
pub fn path_start(text: &str) -> Option<usize> {
    scan_hops(text.as_bytes(), |_, _, _, _| {})
}

/// The byte offset where host completion starts in a partial remote name (`/ssh:me@db` → 8).
pub fn host_start(text: &str) -> Option<usize> {
    let (last, at) = match text.rfind('|') {
        Some(bar) => {
            // A `|` in the path (`/ssh:gate:/x|ssh:`) ends no hop.
            let mut wrapped = false;
            let hops = scan_hops(format!("{}:", &text[..bar]).as_bytes(), |name, _, _, _| {
                wrapped |= method(name).is_some_and(|m| !matches!(m.reach, Reach::Ssh));
            })?;
            if wrapped || hops != bar + 1 {
                return None;
            }
            (&text[bar + 1..], bar + 1)
        }
        None => (text.strip_prefix('/')?, 1),
    };
    let (name, hop) = last.split_once(':')?;
    let reaches = match method(name)?.reach {
        Reach::Ssh => true,
        Reach::Program(_) => at == 1,
        Reach::Wrap(_) => false,
    };
    if !reaches || hop.contains('/') || hop_end(hop.as_bytes()).is_some() {
        return None;
    }
    let user = match hop.rfind('@') {
        Some(0) => return None,
        Some(sign) => sign + 1,
        None => 0,
    };
    Some(at + name.len() + 1 + user)
}

/// Program hops supply their own host completion. SSH names come from configuration files.
pub fn program_hosts(text: &str) -> Option<HostListing> {
    host_start(text)?;
    let name = text.strip_prefix('/')?.split_once(':')?.0;
    match method(name)?.reach {
        Reach::Program(program) => Some(program.hosts),
        Reach::Ssh | Reach::Wrap(_) => None,
    }
}

pub fn first_hop_methods() -> Vec<Method> {
    METHODS
        .read()
        .iter()
        .filter(|m| match m.reach {
            Reach::Ssh => SSH_RUNS,
            Reach::Program(_) => true,
            Reach::Wrap(_) => false,
        })
        .copied()
        .collect()
}

/// Lists distributions at the WSL share root (`//wsl.localhost/`).
pub fn share_hosts(path: &Path) -> Option<HostListing> {
    let wsl = method(crate::remote::wsl::WSL)?;
    if !crate::remote::wsl::is_share_root(&path.to_string_lossy()) {
        return None;
    }
    match wsl.reach {
        Reach::Program(program) => Some(program.hosts),
        Reach::Ssh | Reach::Wrap(_) => None,
    }
}

/// Return an empty listing even without WSL so completion never tries to read `//` as a directory.
pub fn share_servers(path: &Path) -> Option<fn() -> Vec<String>> {
    if !crate::path::is_share_start_in(&path.to_string_lossy(), crate::path::Style::HOST) {
        return None;
    }
    fn wsl_servers() -> Vec<String> {
        vec!["wsl.localhost".to_owned(), "wsl$".to_owned()]
    }
    fn none() -> Vec<String> {
        Vec::new()
    }
    Some(if method(crate::remote::wsl::WSL).is_some() {
        wsl_servers
    } else {
        none
    })
}

/// Map WSL shares to `/wsl:` so processes and file operations run inside the distribution.
pub fn as_remote(path: &Path) -> std::borrow::Cow<'_, Path> {
    use std::borrow::Cow;
    if method(crate::remote::wsl::WSL).is_none() {
        return Cow::Borrowed(path);
    }
    let text = path.to_string_lossy();
    match crate::remote::wsl::share_name(&text) {
        Some(name) => Cow::Owned(PathBuf::from(name)),
        None => Cow::Borrowed(path),
    }
}

/// Windows treats a leading `/` as relative to the current drive, even for remote names.
pub fn is_absolute(path: &Path) -> bool {
    path.is_absolute() || is_remote(path) || crate::remote::wsl::is_share_root(&path.to_string_lossy())
}

/// Stop at the remote root to avoid stepping onto the local `/`. Only the host knows the parent of `~`.
pub fn parent(path: &Path) -> Option<PathBuf> {
    let Some(name) = RemoteName::parse(path) else {
        return path.parent().map(Path::to_path_buf);
    };
    let host = name.path();
    if [Path::new(""), Path::new("/"), Path::new("~")].contains(&host) {
        return None;
    }
    let up = host.parent().unwrap_or(Path::new(""));
    // An empty path would mean root, but a relative name starts in the login home.
    let up = if up.as_os_str().is_empty() && !crate::path::is_posix_absolute(host) {
        Path::new("~")
    } else {
        up
    };
    Some(name.with_path(up).to_path())
}

/// Returns the byte offset after the final hop. Reject leading `-` in users and hosts
/// because a program could interpret them as options.
fn scan_hops<'a>(
    bytes: &'a [u8],
    mut each: impl FnMut(&'a str, Option<&'a str>, &'a str, Option<u16>),
) -> Option<usize> {
    if bytes.first() != Some(&b'/') {
        return None;
    }
    let mut at = 1;
    let mut wrapped = false;
    // A following SSH hop turns the preceding user into a jump user.
    let mut before: Option<&str> = None;
    loop {
        let rest = &bytes[at..];
        let colon = rest.iter().position(|&b| b == b':' || b == b'/')?;
        if rest[colon] != b':' {
            return None;
        }
        let name = std::str::from_utf8(&rest[..colon]).ok()?;
        let reach = method(name)?.reach;
        match reach {
            Reach::Ssh if wrapped => return None,
            Reach::Ssh => {}
            Reach::Program(_) if at != 1 => return None,
            Reach::Program(_) => wrapped = true,
            Reach::Wrap(_) if at == 1 => return None,
            Reach::Wrap(_) => wrapped = true,
        }
        let hop = &rest[colon + 1..];
        let end = hop_end(hop)?;
        let (user, host, port) = hop_parts(std::str::from_utf8(&hop[..end]).ok()?)?;
        if (at == 1 && host.is_empty()) || host.starts_with('-') || user.is_some_and(|u| u.starts_with('-')) {
            return None;
        }
        if matches!(reach, Reach::Ssh) {
            let jump = before.is_none_or(|user| is_ssh_user(user, true));
            if !jump || !is_ssh_host(host) || !user.is_none_or(|user| is_ssh_user(user, false)) {
                return None;
            }
            before = user;
        }
        each(name, user, host, port);
        at += colon + 1 + end + 1;
        if hop[end] == b':' {
            return Some(at);
        }
    }
}

fn hop_end(rest: &[u8]) -> Option<usize> {
    let mut bracket = false;
    for (i, &b) in rest.iter().enumerate() {
        match b {
            b'[' => bracket = true,
            b']' => bracket = false,
            b'/' if !bracket => return None,
            b'|' | b':' if !bracket => return Some(i),
            _ => {}
        }
    }
    None
}

fn prefix_of(hops: &[Hop]) -> String {
    let mut out = String::from("/");
    for (i, hop) in hops.iter().enumerate() {
        if i > 0 {
            out.push('|');
        }
        hop.write(&mut out);
    }
    out.push(':');
    out
}

fn join_prefix(prefix: &str, path: &Path) -> PathBuf {
    let mut name = OsString::from(prefix);
    name.push(path.as_os_str());
    PathBuf::from(name)
}

#[cfg(unix)]
fn path_of_bytes(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(OsStr::from_bytes(bytes))
}

/// Windows `Path::join` may have inserted backslashes in a host path.
#[cfg(not(unix))]
fn path_of_bytes(bytes: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(bytes).replace('\\', "/"))
}

#[cfg(unix)]
fn host_join(home: &Path, rest: &Path) -> PathBuf {
    home.join(rest)
}

/// A Unix host would read the separator from Windows `Path::join` as part of a name.
#[cfg(not(unix))]
fn host_join(home: &Path, rest: &Path) -> PathBuf {
    let home = home.to_string_lossy();
    let home = home.trim_end_matches('/');
    let rest = rest.to_string_lossy().replace('\\', "/");
    PathBuf::from(format!("{home}/{rest}"))
}

#[derive(Clone, Copy, Debug)]
pub enum Reach {
    Ssh,
    /// Wrap the command on the previous host, e.g. with `sudo`.
    Wrap(fn(&Hop, &str) -> String),
    /// A local program such as `wsl.exe` can only be the first hop and has no master.
    Program(&'static Program),
}

/// Dropping the future stops the listing.
pub type HostListing = fn() -> BoxFuture<'static, io::Result<Vec<String>>>;

#[derive(Debug)]
pub struct Program {
    /// The second argument is the host's `/bin/sh` command line.
    pub argv: fn(&Hop, &str) -> Vec<OsString>,
    pub env: &'static [(&'static str, &'static str)],
    pub hosts: HostListing,
}

#[derive(Clone, Copy, Debug)]
pub struct Method {
    pub name: &'static str,
    pub reach: Reach,
    pub default_user: Option<&'static str>,
}

static METHODS: LazyLock<RwLock<Vec<Method>>> = LazyLock::new(|| {
    let mut methods = vec![Method {
        name: SSH,
        reach: Reach::Ssh,
        default_user: None,
    }];
    if crate::remote::wsl::offered() {
        methods.push(crate::remote::wsl::METHOD);
    }
    RwLock::new(methods)
});

pub fn register_method(m: Method) {
    let mut methods = METHODS.write();
    methods.retain(|known| known.name != m.name);
    methods.push(m);
}

pub fn method(name: &str) -> Option<Method> {
    METHODS.read().iter().find(|m| m.name == name).copied()
}

fn pairs(env: &[(OsString, OsString)]) -> Vec<OsString> {
    env.iter()
        .map(|(name, value)| {
            let mut pair = name.clone();
            pair.push("=");
            pair.push(value);
            pair
        })
        .collect()
}

/// `p` passes plain arguments. In `d` mode each argument starts with `r` for literal bytes
/// or `e` for octal escapes. The trailing `x` protects newlines from command substitution.
const PROLOGUE: &str = concat!(
    "LC_ALL=C; export LC_ALL; if [ \"$1\" = d ]; then shift; n=$#; while [ \"$n\" -gt 0 ]; do a=$1; shift; ",
    "case $a in e*) a=$(printf \"x${a#e}x\"); a=${a#x}; a=${a%x};; *) a=${a#r};; esac; ",
    "set -- \"$@\" \"$a\"; n=$((n-1)); done; else shift; fi; ",
    "fail() { printf \"%s\\n\" \"$1\" >&2; exit 1; }; printf \"\\036ned\\036\"; "
);

/// The login shell parses the single-quoted script before `/bin/sh`. Avoid `'`, `!`,
/// newlines and doubled backslashes. Pass arbitrary bytes in `args`.
pub fn login_line(script: &str, args: &[&OsStr]) -> String {
    debug_assert!(
        reads_alike(script),
        "a script every login shell reads alike: {script}"
    );
    let plain = args
        .iter()
        .all(|arg| arg.as_encoded_bytes().iter().copied().all(plain_byte));
    let mut line = String::with_capacity(PROLOGUE.len() + script.len() + 32);
    line.push_str("exec /bin/sh -c '");
    line.push_str(PROLOGUE);
    line.push_str(script);
    line.push_str(if plain { "' sh p" } else { "' sh d" });
    for arg in args {
        line.push(' ');
        push_word(arg.as_encoded_bytes(), !plain, &mut line);
    }
    line
}

fn reads_alike(script: &str) -> bool {
    !script.contains(['\'', '!', '\n']) && !script.contains("\\\\")
}

/// `!` triggers csh history expansion and `%` is special to `printf`.
fn plain_byte(b: u8) -> bool {
    (0x20..0x7f).contains(&b) && !b"'\\!%".contains(&b)
}

fn push_word(arg: &[u8], encoded: bool, out: &mut String) {
    out.push('\'');
    if !encoded {
        out.extend(arg.iter().map(|&b| char::from(b)));
    } else if arg.iter().copied().all(plain_byte) {
        out.push('r');
        out.extend(arg.iter().map(|&b| char::from(b)));
    } else {
        out.push('e');
        for &b in arg {
            if plain_byte(b) {
                out.push(char::from(b));
            } else {
                let _ = write!(out, "\\{b:03o}");
            }
        }
    }
    out.push('\'');
}

pub fn after_sentinel(out: &[u8]) -> Option<&[u8]> {
    let at = out
        .windows(SENTINEL.len())
        .position(|window| window == SENTINEL)?;
    Some(&out[at + SENTINEL.len()..])
}

/// Read at each start because the API server exports `SSH_ASKPASS` after editor startup.
pub type EnvSource = Arc<dyn Fn() -> Vec<(OsString, OsString)> + Send + Sync>;

pub type EventSink = Arc<dyn Fn(ConnectionEvent) + Send + Sync>;

#[derive(Clone)]
pub struct SshConfig {
    /// Requires I/O and signal drivers.
    pub rt: tokio::runtime::Handle,
    pub env: EnvSource,
    pub control_dir: PathBuf,
    pub events: EventSink,
}

impl std::fmt::Debug for SshConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshConfig")
            .field("control_dir", &self.control_dir)
            .finish_non_exhaustive()
    }
}

pub fn control_dir(runtime: &Path) -> PathBuf {
    let dir = runtime.join("ssh");
    if dir.as_os_str().len() <= CONTROL_DIR_ROOM {
        return dir;
    }
    std::env::temp_dir().join(format!("ned-ssh-{}", crate::ipc::euid()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectionEventKind {
    Opening,
    Reopening,
    Opened,
    Failed(String),
    Closed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionEvent {
    pub host: String,
    pub kind: ConnectionEventKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ConnectionKey(Arc<[Hop]>);

impl ConnectionKey {
    pub fn hops(&self) -> &[Hop] {
        &self.0
    }

    fn ssh_hops(&self) -> &[Hop] {
        let count = self
            .0
            .iter()
            .take_while(|hop| matches!(method(&hop.method).map(|m| m.reach), Some(Reach::Ssh)))
            .count();
        &self.0[..count]
    }

    pub fn prefix(&self) -> String {
        prefix_of(&self.0)
    }
}

impl FileTools {
    fn functions(self) -> String {
        [
            LOOKUP,
            if self.mv_t { GNU_MOVE } else { BSD_MOVE },
            if self.ln_t { GNU_LINK } else { BSD_LINK },
            if self.cp_t { GNU_COPY } else { BSD_COPY },
            if self.readlink_f { READLINK_REAL } else { REALPATH },
            if self.sync_file { SYNC_FILE } else { NO_SYNC },
            // The overwrite script needs the Perl sync method tested by the probe.
            if self.sync_file {
                OVERWRITE
            } else {
                PLAIN_OVERWRITE
            },
        ]
        .concat()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Output {
    /// How `ssh` ended: the command's exit status, or 255 when `ssh` itself failed.
    pub status: ProcessExit,
    pub stdout: Bytes,
    pub stderr: Bytes,
}

impl Output {
    pub fn success(&self) -> bool {
        self.status == ProcessExit::Code(0)
    }
    fn without_greeting(self) -> Self {
        let stdout = after_sentinel(&self.stdout).map_or_else(Bytes::new, |body| {
            self.stdout.slice(self.stdout.len() - body.len()..)
        });
        Self { stdout, ..self }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshCommand {
    pub program: OsString,
    /// For SSH, the remote command line comes last.
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
}

type OpeningRun =
    futures_util::future::Shared<BoxFuture<'static, (Result<Output, (io::ErrorKind, String)>, Instant)>>;

/// Only `Open` may prompt. Batch runs can reopen a lost master if keys suffice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Open,
    Batch,
    Signal,
    Stop,
}

/// The time budget includes a retry.
enum BatchLimit {
    Bytes(usize),
    Time(Duration),
}

#[derive(Clone, Copy)]
enum Retry {
    BeforeSentinel,
    OnlyIfRefused,
}

async fn within_budget<T>(remaining: &mut Option<Duration>, run: impl Future<Output = T>) -> io::Result<T> {
    let Some(left) = remaining else {
        return Ok(run.await);
    };
    let start = tokio::time::Instant::now();
    let result = tokio::time::timeout(*left, run).await;
    *left = left.saturating_sub(start.elapsed());
    result.map_err(|_| io::ErrorKind::TimedOut.into())
}

/// Each hop chain has its own probe, but chains with the same SSH hops share a master socket.
pub struct Connection {
    key: ConnectionKey,
    socket: Arc<str>,
    config: Arc<SshConfig>,
    probe: Mutex<Option<Arc<Probe>>>,
    lost: Mutex<bool>,
    opening: tokio::sync::Mutex<()>,
    /// Dropping a waiter must not cancel a password prompt that another request can reuse.
    running: Mutex<Option<(OpeningRun, tokio::task::AbortHandle)>>,
    /// Count completed attempts so waiters share a failure even after [`RETRY_GAP`].
    openings: AtomicU64,
    failure: Mutex<Option<(io::ErrorKind, String, Instant)>>,
    sessions: Sessions,
    pub(crate) host: crate::remote::host::Cache,
    stats: Mutex<StatQueue>,
    forgotten: tokio::sync::watch::Sender<bool>,
    /// Mixed into the host's device numbers to distinguish remote file ids from local ones.
    salt: u64,
    relays: Arc<crate::remote::relay::Relays>,
}

#[derive(Default)]
struct StatQueue {
    waiting: Vec<(RemoteName, oneshot::Sender<io::Result<Stat>>)>,
    draining: Option<tokio::task::JoinHandle<()>>,
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("key", &self.key)
            .field("open", &self.probe.lock().is_some())
            .finish_non_exhaustive()
    }
}

impl Connection {
    fn new(key: ConnectionKey, config: Arc<SshConfig>, socket: Arc<str>) -> Connection {
        let salt = xxhash_rust::xxh3::xxh3_64(key.prefix().as_bytes());
        Connection {
            key,
            socket,
            config,
            probe: Mutex::new(None),
            lost: Mutex::new(false),
            opening: tokio::sync::Mutex::new(()),
            running: Mutex::new(None),
            openings: AtomicU64::new(0),
            failure: Mutex::new(None),
            sessions: Sessions::new(SESSIONS),
            host: Default::default(),
            stats: Mutex::new(StatQueue::default()),
            forgotten: tokio::sync::watch::Sender::new(false),
            salt,
            relays: Arc::default(),
        }
    }

    pub fn key(&self) -> &ConnectionKey {
        &self.key
    }

    pub fn label(&self) -> String {
        self.key.0.last().map(Hop::label).unwrap_or_default()
    }

    pub fn probe(&self) -> Option<Arc<Probe>> {
        self.probe.lock().clone()
    }

    /// Drop optional work when cleanup forgets this connection, even before its first poll.
    pub async fn until_cleanup<F: Future>(&self, work: F) -> Option<F::Output> {
        let mut forgotten = self.forgotten.subscribe();
        tokio::select! {
            biased;
            _ = forgotten.wait_for(|&gone| gone) => None,
            result = work => Some(result),
        }
    }

    pub fn opens_unasked(&self) -> bool {
        self.program().is_some()
    }

    /// Concurrent requests share one prompt and its result. After failure, a new request can
    /// retry once [`RETRY_GAP`] elapses.
    pub async fn open(&self) -> io::Result<Arc<Probe>> {
        if let Some(probe) = self.probe() {
            return Ok(probe);
        }
        let seen = self.openings.load(Ordering::Acquire);
        let _turn = self.opening.lock().await;
        if let Some(probe) = self.probe() {
            return Ok(probe);
        }
        if let Some((kind, why, at)) = self.failure.lock().clone()
            && (self.openings.load(Ordering::Acquire) != seen || at.elapsed() < RETRY_GAP)
        {
            return Err(io::Error::new(kind, why));
        }
        // If all waiters left, reuse a successful opening but only a recent failure.
        let running = self.running.lock().as_ref().map(|(run, _)| run.clone());
        let running = running.filter(|run| match run.clone().now_or_never() {
            Some((Ok(out), _)) if out.success() => true,
            Some((_, ended)) => ended.elapsed() < RETRY_GAP,
            None => true,
        });
        let run = match running {
            Some(run) => run,
            None => {
                let again = std::mem::take(&mut *self.lost.lock());
                self.tell(if again {
                    ConnectionEventKind::Reopening
                } else {
                    ConnectionEventKind::Opening
                });
                let (run, abort) = self.opening_run();
                *self.running.lock() = Some((run.clone(), abort));
                run
            }
        };
        // Cleanup must be able to take and abort the run even while a stat batch awaits it.
        drop(_turn);
        let (ran, _) = run.clone().await;
        let _turn = self.opening.lock().await;
        if !self
            .running
            .lock()
            .as_ref()
            .is_some_and(|(current, _)| current.ptr_eq(&run))
        {
            // Another waiter published the answer, or cleanup retired this opening.
            if let Some(probe) = self.probe() {
                return Ok(probe);
            }
            if let Some((kind, why, _)) = self.failure.lock().clone() {
                return Err(io::Error::new(kind, why));
            }
            return Err(io::ErrorKind::Interrupted.into());
        }
        self.running.lock().take();
        let opened = ran
            .map_err(|(kind, why)| io::Error::new(kind, why))
            .and_then(|out| {
                if out.success() {
                    Probe::read(&self.label(), &out.stdout)
                } else if self.program().is_some() && after_sentinel(&out.stdout).is_none() {
                    // A missing distribution can leave only wsl.exe's own diagnostic.
                    let said = crate::remote::wsl::text(&out.stderr);
                    let said = if said.trim().is_empty() {
                        crate::remote::wsl::text(&out.stdout)
                    } else {
                        said
                    };
                    let last = said.lines().rev().map(str::trim).find(|line| !line.is_empty());
                    Err(io::Error::new(
                        io::ErrorKind::NotConnected,
                        format!("{}: {}", self.label(), last.unwrap_or("not connected")),
                    ))
                } else {
                    Err(ssh_error(&self.label(), &out))
                }
            });
        *self.failure.lock() = opened
            .as_ref()
            .err()
            .map(|e| (e.kind(), e.to_string(), Instant::now()));
        self.openings.fetch_add(1, Ordering::Release);
        match opened {
            Ok(probe) => {
                let probe = Arc::new(probe);
                *self.probe.lock() = Some(Arc::clone(&probe));
                self.tell(ConnectionEventKind::Opened);
                Ok(probe)
            }
            Err(err) => {
                self.tell(ConnectionEventKind::Failed(err.to_string()));
                Err(err)
            }
        }
    }

    /// A master that has already exited counts as closed.
    pub async fn close(&self) -> io::Result<()> {
        let _turn = self.opening.lock().await;
        self.drain().await;
        self.probe.lock().take();
        self.stop_master().await
    }

    async fn stop_master(&self) -> io::Result<()> {
        self.run_ssh(Mode::Stop, "", None, None).await?;
        self.tell(ConnectionEventKind::Closed);
        Ok(())
    }

    async fn drain(&self) {
        // Retire both the active batch and its successors before releasing the
        // opening lock. A detached batch could otherwise start a new prompt.
        let draining = {
            let mut queue = self.stats.lock();
            queue.waiting.clear();
            queue.draining.take()
        };
        if let Some(task) = draining {
            task.abort();
            let _ = task.await;
        }
        // Explicit cleanup lets the next access ask again even within RETRY_GAP.
        self.failure.lock().take();
        let opening = self.running.lock().take();
        if let Some((run, abort)) = opening {
            abort.abort();
            let _ = run.await;
        }
        *self.lost.lock() = false;
        self.relays.clear();
    }

    /// Defaults to the login home. Strips login shell output before [`SENTINEL`].
    pub async fn exec(
        &self,
        argv: &[OsString],
        cwd: Option<&Path>,
        env: &[(OsString, OsString)],
    ) -> io::Result<Output> {
        let out = self.run_line(&exec_line(argv, cwd, env), None, None).await?;
        Ok(out.without_greeting())
    }

    /// Bypass file and relay queues. The job needing the signal may hold the last blocking thread.
    /// Only the original session can confirm the result.
    pub(crate) async fn run_signal(&self, probe: &Arc<Probe>, argv: &[OsString]) -> io::Result<bool> {
        if !self.probe().is_some_and(|active| Arc::ptr_eq(&active, probe)) {
            return Ok(false);
        }
        let line = self.probed_line(probe, &exec_line(argv, None, &[]));
        let out = self.run_ssh(Mode::Signal, &line, None, None).await?;
        Ok(out.success() && after_sentinel(&out.stdout).is_some())
    }

    /// Call after [`Connection::open`]. [`SENTINEL`] separates any greeting from command output.
    pub fn command(
        &self,
        argv: &[OsString],
        cwd: Option<&Path>,
        env: &[(OsString, OsString)],
        tty: bool,
    ) -> SshCommand {
        let line = self.wrapped(&exec_line(argv, cwd, env));
        if let Some(program) = self.program() {
            let mut argv = (program.argv)(&self.key.0[0], &line).into_iter();
            return SshCommand {
                program: argv.next().unwrap_or_default(),
                args: argv.collect(),
                env: program_env(program),
            };
        }
        let mut args = self.ssh_args(Mode::Batch, tty);
        args.push(OsString::from(line));
        SshCommand {
            program: OsString::from(SSH),
            args,
            env: askpass_env(&(self.config.env)()),
        }
    }

    /// Starting `wsl.exe` can outlast a short job. Try a relay first and fall back to
    /// [`Connection::command`] on [`Streamed::Refused`]. Unmerged stderr arrives at the end.
    #[expect(clippy::too_many_arguments, reason = "a job's run and its output")]
    pub async fn stream<P: crate::remote::relay::Pieces>(
        &self,
        argv: &[OsString],
        cwd: Option<&Path>,
        env: &[(OsString, OsString)],
        input: Option<Bytes>,
        merged: bool,
        abort: crate::remote::relay::Abort,
        out: P,
    ) -> Streamed<P> {
        let Some(program) = self.program() else {
            return Streamed::Refused(out);
        };
        let mut relay_env = (self.config.env)();
        relay_env.extend(program_env(program));
        let start = relay_start(program, &self.key.0[0], relay_env);
        let line = self.wrapped(&exec_line(argv, cwd, env));
        self.relays
            .stream(&self.config.rt, start, line, input, merged, abort, out)
            .await
    }

    pub fn relays_jobs(&self) -> bool {
        self.program().is_some()
    }

    fn program(&self) -> Option<&'static Program> {
        match method(&self.key.0.first()?.method)?.reach {
            Reach::Program(program) => Some(program),
            Reach::Ssh | Reach::Wrap(_) => None,
        }
    }

    /// Start the first batch immediately. Requests arriving during a batch share the next one.
    async fn stat(self: &Arc<Self>, path: RemoteName) -> io::Result<Stat> {
        // A poll must not join a foreground batch that can reopen the connection.
        if polling() {
            let (_, mut stats) = self.stat_paths(|home| vec![path.host_path(home)]).await?;
            return stats.pop().ok_or_else(|| unexpected(&self.label()))?;
        }
        let (tx, rx) = oneshot::channel();
        {
            let mut queue = self.stats.lock();
            queue.waiting.push((path, tx));
            if queue.draining.is_none() {
                let conn = Arc::clone(self);
                queue.draining = Some(self.config.rt.spawn(async move { conn.drain_stats().await }));
            }
        }
        rx.await
            .unwrap_or_else(|_| Err(io::ErrorKind::Interrupted.into()))
    }

    async fn drain_stats(&self) {
        loop {
            let batch = {
                let mut queue = self.stats.lock();
                queue.waiting.retain(|(_, answer)| !answer.is_closed());
                if queue.waiting.is_empty() {
                    queue.draining = None;
                    return;
                }
                std::mem::take(&mut queue.waiting)
            };
            self.answer_stats(batch).await;
        }
    }

    async fn answer_stats(&self, batch: Vec<(RemoteName, oneshot::Sender<io::Result<Stat>>)>) {
        let (names, mut answers): (Vec<_>, Vec<_>) = batch.into_iter().unzip();
        let lookup = self.stat_paths(|home| names.iter().map(|n| n.host_path(home)).collect());
        let result = tokio::select! {
            result = lookup => result,
            () = async {
                for answer in &mut answers {
                    answer.closed().await;
                }
            } => return,
        };
        let results = result.map(|(_, stats)| stats).unwrap_or_else(|err| {
            names
                .iter()
                .map(|_| Err(io::Error::new(err.kind(), err.to_string())))
                .collect()
        });
        for (answer, result) in answers.into_iter().zip(results) {
            let _ = answer.send(result);
        }
    }

    async fn run(
        &self,
        script: &str,
        args: &[&OsStr],
        input: Option<Bytes>,
        limit: Option<usize>,
    ) -> io::Result<Output> {
        self.run_line(&login_line(script, args), input, limit).await
    }

    /// Once ned receives [`SENTINEL`], it never retries. Status 255 can be the command's own exit
    /// status or a connection lost partway, whose outcome only the host knows.
    async fn run_line(&self, line: &str, input: Option<Bytes>, limit: Option<usize>) -> io::Result<Output> {
        self.run_probed(
            |_| Ok((line.to_owned(), input.clone())),
            limit.map(BatchLimit::Bytes),
            Retry::BeforeSentinel,
        )
        .await
        .map(|(_, out)| out)
    }

    /// The command and its input can both contain paths relative to the login's home.
    /// Each attempt prepares both with the probe for its session.
    async fn run_probed(
        &self,
        mut prepare: impl FnMut(&Probe) -> io::Result<(String, Option<Bytes>)> + Send,
        limit: Option<BatchLimit>,
        policy: Retry,
    ) -> io::Result<(Arc<Probe>, Output)> {
        let program = self.program().is_some();
        let (bytes, mut remaining) = match limit {
            Some(BatchLimit::Bytes(bytes)) => (Some(bytes), None),
            Some(BatchLimit::Time(time)) => (None, Some(time)),
            None => (None, None),
        };
        let mut retried = false;
        loop {
            // Only SSH logins can be waiting for an answer from the user.
            let probe = if polling() {
                self.probe().ok_or(io::ErrorKind::NotConnected)?
            } else if program {
                within_budget(&mut remaining, self.open()).await??
            } else {
                self.open().await?
            };
            let (line, input) = prepare(&probe)?;
            let line = self.probed_line(&probe, &line);
            let out = within_budget(&mut remaining, self.run_batch(&line, input, bytes))
                .await?
                .inspect_err(|err| {
                    if !polling() || err.kind() != io::ErrorKind::WouldBlock {
                        self.lose(&probe);
                    }
                })?;
            if after_sentinel(&out.stdout).is_some() {
                return Ok((probe, out));
            }
            self.check_session_limit(&out)?;
            let failed = out.status == ProcessExit::Code(SSH_FAILED);
            if failed || (program && !out.success()) {
                self.lose(&probe);
            }
            // A dropped reply can lose even the sentinel after a successful write or removal.
            // SESSION_CHANGED is emitted before the host starts the command.
            let retry = failed
                && !retried
                && ((!program && matches!(policy, Retry::BeforeSentinel))
                    || out
                        .stderr
                        .split(|b| *b == b'\n')
                        .any(|line| line == SESSION_CHANGED.as_bytes()));
            if !retry || polling() {
                return Ok((probe, out));
            }
            tracing::debug!(target: "ned_platform", host = %self.label(), "reopening the remote session");
            retried = true;
        }
    }

    /// Before the sentinel, a full master can send SSH to a different session. Keep the master
    /// and report its refusal instead of the fallback's authentication or session error.
    fn check_session_limit(&self, out: &Output) -> io::Result<()> {
        if out.status == ProcessExit::Code(SSH_FAILED)
            && self.program().is_none()
            && let Some(line) = String::from_utf8_lossy(&out.stderr)
                .lines()
                .find(|line| line.contains("Session open refused by peer"))
        {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                format!("{}: {line}", self.label()),
            ));
        }
        Ok(())
    }

    /// A WSL distribution can restart independently of its VM. The PID namespace identifies
    /// the distribution within a boot. Inspect the outer hop before a sudo/container wrap.
    fn session_id(&self) -> &'static str {
        if self.program().is_some() {
            r#"$(boot=; { read -r boot < /proc/sys/kernel/random/boot_id; } 2>/dev/null; ns=$(readlink /proc/self/ns/pid 2>/dev/null); printf "%s" "$boot$ns")"#
        } else {
            "$SSH_CONNECTION"
        }
    }

    /// Reject a replacement master or relay before the sentinel so we can safely probe again.
    fn probed_line(&self, probe: &Probe, line: &str) -> String {
        let line = self.wrapped(line);
        if let Some(session) = &probe.session {
            let sentinel = crate::remote::SENTINEL_PRINT;
            let id = self.session_id();
            let guard = format!(
                r#"[ "{id}" = "{session}" ] || {{ echo "{SESSION_CHANGED}" >&2; exit 255; }}; {sentinel}"#
            );
            return line.replacen(sentinel, &guard, 1);
        }
        line
    }

    /// Do not discard a newer connection opened by another run.
    fn lose(&self, probe: &Arc<Probe>) {
        let mut current = self.probe.lock();
        if current.as_ref().is_some_and(|now| Arc::ptr_eq(now, probe)) {
            *current = None;
            *self.lost.lock() = true;
        }
    }

    async fn run_batch(&self, line: &str, input: Option<Bytes>, limit: Option<usize>) -> io::Result<Output> {
        let background = BACKGROUND_READ.try_with(Clone::clone).ok();
        let _group = background.as_ref().map(|cancel| self.sessions.background(cancel));
        let _session = self
            .sessions
            .acquire(background.as_ref())
            .await
            .ok_or_else(|| io::Error::other("the connection is closed"))?;
        if polling() {
            let limit = limit.unwrap_or(usize::MAX);
            return match self
                .relays
                .run(&self.config.rt, None, line.to_owned(), input, limit)
                .await
            {
                Some(result) => result,
                // Busy relays still belong to the current session. Try again next poll.
                None if self.relays.live() > 0 => Err(io::ErrorKind::WouldBlock.into()),
                None => Err(io::ErrorKind::NotConnected.into()),
            };
        }
        self.run_ssh(Mode::Batch, line, input, limit).await
    }

    /// The last hop must be innermost.
    fn wrapped(&self, line: &str) -> String {
        let mut line = line.to_owned();
        for hop in self.key.0.iter().rev() {
            if let Some(Reach::Wrap(wrap)) = method(&hop.method).map(|m| m.reach) {
                line = wrap(hop, &line);
            }
        }
        line
    }

    fn ssh_args(&self, mode: Mode, tty: bool) -> Vec<OsString> {
        let ssh_hops = self.key.ssh_hops();
        let mut args: Vec<OsString> = Vec::with_capacity(24);
        let mut option = |value: String| {
            args.push(OsString::from("-o"));
            args.push(OsString::from(value));
        };
        option(format!(
            "ControlPath={}",
            self.config.control_dir.join(&*self.socket).display()
        ));
        if mode != Mode::Stop {
            option("ControlMaster=auto".to_owned());
            option(format!("ControlPersist={}", PERSIST.as_secs()));
            option("ServerAliveInterval=15".to_owned());
            option("ServerAliveCountMax=3".to_owned());
            option("ConnectTimeout=20".to_owned());
            let batch = if mode == Mode::Open { "no" } else { "yes" };
            option(format!("BatchMode={batch}"));
        }
        if mode == Mode::Stop {
            // Stop accepting clients without terminating their running sessions.
            args.extend(["-O", "stop"].map(OsString::from));
        } else {
            args.push(OsString::from(if tty { "-tt" } else { "-T" }));
            args.push(OsString::from("-x"));
        }
        let Some((last, jumps)) = ssh_hops.split_last() else {
            return args;
        };
        if !jumps.is_empty() {
            let jumps: Vec<String> = jumps.iter().map(jump_of).collect();
            args.push(OsString::from("-J"));
            args.push(OsString::from(jumps.join(",")));
        }
        if let Some(port) = last.port {
            args.push(OsString::from("-p"));
            args.push(OsString::from(port.to_string()));
        }
        if let Some(user) = &last.user {
            args.push(OsString::from("-l"));
            args.push(OsString::from(&**user));
        }
        args.push(OsString::from("--"));
        args.push(OsString::from(&*last.host));
        args
    }

    fn opening_run(&self) -> (OpeningRun, tokio::task::AbortHandle) {
        // Capture the outer session before a sudo or container hop changes the environment.
        let sentinel = crate::remote::SENTINEL_PRINT;
        let id = self.session_id();
        let opening = format!(r#"{sentinel}printf "%s\0" "{id}"; "#);
        let line = self
            .wrapped(&login_line(&PROBE, &[]))
            .replacen(sentinel, &opening, 1);
        let run = self.ssh_run(Mode::Open, &line, None, None);
        // A failed run can outlive its last waiter, so the task records its own end time.
        let task = self.config.rt.spawn(async move { (run.await, Instant::now()) });
        let abort = task.abort_handle();
        let future = async move {
            match task.await {
                Ok((Ok(out), ended)) => (Ok(out), ended),
                Ok((Err(err), ended)) => (Err((err.kind(), err.to_string())), ended),
                Err(err) => (
                    Err((
                        io::ErrorKind::Interrupted,
                        format!("the remote operation stopped: {err}"),
                    )),
                    Instant::now(),
                ),
            }
        }
        .boxed()
        .shared();
        (future, abort)
    }

    /// Dropping the future aborts the task, but an active relay batch may finish.
    async fn run_ssh(
        &self,
        mode: Mode,
        line: &str,
        input: Option<Bytes>,
        limit: Option<usize>,
    ) -> io::Result<Output> {
        spawn_on(&self.config.rt, self.ssh_run(mode, line, input, limit)).await
    }

    fn ssh_run(
        &self,
        mode: Mode,
        line: &str,
        input: Option<Bytes>,
        limit: Option<usize>,
    ) -> BoxFuture<'static, io::Result<Output>> {
        let mut env = (self.config.env)();
        let (program, args, dir) = match self.program() {
            Some(_) if mode == Mode::Stop => {
                let closed = Output {
                    status: ProcessExit::Code(0),
                    stdout: Bytes::new(),
                    stderr: Bytes::new(),
                };
                return futures_util::future::ready(Ok(closed)).boxed();
            }
            Some(program) if mode == Mode::Batch => {
                env.extend(program_env(program));
                return self.relayed(program, env, line, input, limit);
            }
            Some(program) => {
                env.extend(program_env(program));
                let mut argv = (program.argv)(&self.key.0[0], line).into_iter();
                (argv.next().unwrap_or_default(), argv.collect(), None)
            }
            None if !SSH_RUNS => {
                return futures_util::future::ready(Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "remote files over ssh are not supported on this platform yet",
                )))
                .boxed();
            }
            None => {
                let mut args = self.ssh_args(mode, false);
                if mode != Mode::Stop {
                    args.push(OsString::from(line));
                }
                env.extend(askpass_env(&env));
                let dir = (mode == Mode::Open).then(|| self.config.control_dir.clone());
                (OsString::from(SSH), args, dir)
            }
        };
        let cmd = SpawnCommand {
            program,
            args,
            cwd: PathBuf::from("/"),
            env,
            session: Session::New,
            raw_args: false,
        };
        async move {
            if let Some(dir) = dir {
                crate::ipc::prepare_private_dir(&dir)?;
            }
            run::collect(cmd, input, limit.unwrap_or(usize::MAX)).await
        }
        .boxed()
    }

    fn relayed(
        &self,
        program: &'static Program,
        env: Vec<(OsString, OsString)>,
        line: &str,
        input: Option<Bytes>,
        limit: Option<usize>,
    ) -> BoxFuture<'static, io::Result<Output>> {
        let hop = &self.key.0[0];
        let start = relay_start(program, hop, env.clone());
        let mut argv = (program.argv)(hop, line).into_iter();
        let own = SpawnCommand {
            program: argv.next().unwrap_or_default(),
            args: argv.collect(),
            cwd: PathBuf::from("/"),
            env,
            session: Session::New,
            raw_args: false,
        };
        let (relays, rt, line) = (Arc::clone(&self.relays), self.config.rt.clone(), line.to_owned());
        async move {
            let limit = limit.unwrap_or(usize::MAX);
            match relays.run(&rt, Some(start), line, input.clone(), limit).await {
                Some(ran) => ran,
                None => run::collect(own, input, limit).await,
            }
        }
        .boxed()
    }

    fn tell(&self, kind: ConnectionEventKind) {
        (self.config.events)(ConnectionEvent {
            host: self.label(),
            kind,
        });
    }
}

fn relay_start(program: &Program, hop: &Hop, env: Vec<(OsString, OsString)>) -> crate::remote::relay::Start {
    let mut argv = (program.argv)(hop, crate::remote::relay::LOOP).into_iter();
    crate::remote::relay::Start {
        program: argv.next().unwrap_or_default(),
        args: argv.collect(),
        env,
    }
}

fn jump_of(hop: &Hop) -> String {
    let mut out = String::new();
    hop.write_user_host(&mut out);
    if let Some(port) = hop.port {
        let _ = write!(out, ":{port}");
    }
    out
}

/// SSH runs without a controlling terminal, so route prompts through ned's askpass helper.
fn askpass_env(env: &[(OsString, OsString)]) -> Vec<(OsString, OsString)> {
    if crate::env::var(env, "SSH_ASKPASS").is_none() {
        return Vec::new();
    }
    vec![
        (OsString::from("SSH_ASKPASS_REQUIRE"), OsString::from("force")),
        (OsString::from(ASKPASS_ENDS_SSH), OsString::from("1")),
    ]
}

fn program_env(program: &Program) -> Vec<(OsString, OsString)> {
    program
        .env
        .iter()
        .map(|(name, value)| (OsString::from(name), OsString::from(value)))
        .collect()
}

/// SSH can treat a failed askpass as an empty password and prompt again after cancellation.
pub const ASKPASS_ENDS_SSH: &str = "NED_ASKPASS_ENDS_SSH";

/// Print this on stderr before ending SSH so the opener can distinguish an unanswered prompt.
pub const ASKPASS_UNANSWERED: &str = "ned-askpass: the question was not answered";

/// Only signal a dedicated session started by ned. The group includes any jump host SSH process.
#[cfg(unix)]
#[allow(
    unsafe_code,
    reason = "getpgrp(2), getsid(2), getpid(2) and kill(2) have no safe wrapper"
)]
pub fn end_asking_ssh() -> bool {
    if std::env::var_os(ASKPASS_ENDS_SSH).is_none() {
        return false;
    }
    // SAFETY: getpgrp(2), getsid(2) and getpid(2) have no preconditions and cannot fail for this
    // process.
    let (group, session, own) = unsafe { (libc::getpgrp(), libc::getsid(0), libc::getpid()) };
    if group <= 1 || group != session || group == own {
        return false;
    }
    eprintln!("{ASKPASS_UNANSWERED}");
    // SAFETY: kill(2) on this process's own group (a negative id), which `ssh` leads: it signals
    // nothing outside it.
    unsafe { libc::kill(-group, libc::SIGTERM) == 0 }
}

#[cfg(not(unix))]
pub fn end_asking_ssh() -> bool {
    false
}

/// Use the caller PID to suppress repeated prompts after a refusal.
#[cfg(unix)]
pub fn askpass_caller() -> Option<u32> {
    Some(std::os::unix::process::parent_id())
}

/// Win32-OpenSSH invokes askpass directly. MSYS SSH forks a new stub for each prompt.
/// Follow older parents with the same image to find the original SSH process and avoid reused PIDs.
#[cfg(not(unix))]
pub fn askpass_caller() -> Option<u32> {
    let inspector = crate::proc::inspector();
    let mut caller = inspector.parent(std::process::id())?;
    let Some(image) = inspector.exe(caller) else {
        return Some(caller);
    };
    for _ in 0..64 {
        let Some(up) = inspector.parent(caller) else {
            break;
        };
        let older = match (inspector.start_token(up), inspector.start_token(caller)) {
            (Some(up), Some(caller)) => up <= caller,
            _ => false,
        };
        if !older || inspector.exe(up).as_ref() != Some(&image) {
            break;
        }
        caller = up;
    }
    Some(caller)
}

fn exec_line(argv: &[OsString], cwd: Option<&Path>, env: &[(OsString, OsString)]) -> String {
    let pairs = pairs(env);
    let count = pairs.len().to_string();
    let mut args: Vec<&OsStr> = Vec::with_capacity(3 + pairs.len() + argv.len());
    args.push(OsStr::new(if cwd.is_some() { "1" } else { "0" }));
    args.push(cwd.map_or(OsStr::new(""), Path::as_os_str));
    args.push(OsStr::new(&count));
    args.extend(pairs.iter().map(OsString::as_os_str));
    args.extend(argv.iter().map(OsString::as_os_str));
    login_line(EXEC, &args)
}

/// Dropping the future aborts the task and kills its SSH child.
async fn spawn_on<T: Send + 'static>(
    rt: &tokio::runtime::Handle,
    fut: impl Future<Output = io::Result<T>> + Send + 'static,
) -> io::Result<T> {
    let task = rt.spawn(fut);
    let _abort = AbortOnDrop(task.abort_handle());
    task.await.unwrap_or_else(|err| {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            format!("the remote operation stopped: {err}"),
        ))
    })
}

struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// An empty PATH entry would run programs from a potentially untrusted working directory.
macro_rules! drop_empty_path_entries {
    () => {
        concat!(
            "case :$PATH: in *::*) PATH=$(set -f; IFS=:; q=; ",
            "for d in $PATH; do [ -z \"$d\" ] || q=$q:$d; done; ",
            "q=${q:-:/usr/bin:/bin}; printf %s \"${q#:}\");; esac; "
        )
    };
}
pub(crate) use drop_empty_path_entries;

/// Runs a command: `$1` is 1 when `$2` is its directory, `$3` the number of `NAME=VALUE` pairs, then the
/// pairs and the arguments.
const EXEC: &str = concat!(
    "if [ \"$1\" = 1 ]; then ",
    drop_empty_path_entries!(),
    "cd -- \"$2\" || exit 1; fi; k=$3; shift 3; ",
    "if [ \"$k\" -gt 0 ]; then exec env -- \"$@\"; else exec \"$@\"; fi"
);

/// Without `-T`, a tool can put the source inside a directory at the destination.
const GNU_MOVE: &str = concat!(
    // GNU mv -n can either fail or succeed without moving when the destination exists.
    r#"ninstall_new() { mv -nT -- "$1" "$2" || { "#,
    r#"if npresent "$2"; then fail "File exists"; fi; return 1; }; "#,
    r#"if npresent "$1"; then fail "File exists"; fi; }; "#,
    r#"nmove_new() { if npresent "$2"; then fail "File exists"; fi; ninstall_new "$1" "$2"; }; "#,
    r#"nmv() { mv -fT -- "$1" "$2"; }; "#,
);
const GNU_LINK: &str = concat!(
    r#"nsymlink() { ln -sT -- "$1" "$2"; }; "#,
    r#"nlink() { ln -T -- "$1" "$2"; }; "#,
);
const GNU_COPY: &str = r#"ncp() { cp -T$1 -- "$2" "$3"; }; "#;

/// An optional lookup sets nk on success and returns false only for ENOENT. Run it in
/// the calling shell so any other failure stops the operation, even inside an if or while.
const LOOKUP: &str = concat!(
    r#"npresent() { nk=$(nkind "$1" 2>&1) && return 0; case "$nk" in "#,
    r#"*": No such file or directory"|*": No such file or directory (os error 2)") nk=; return 1;; "#,
    r#"*) fail "${nk:-cannot read file attributes}";; esac; }; "#,
    r#"ndir() { npresent "$1" && [ "$nk" = d ]; }; "#,
);
/// Test linking before claiming the source so it can be restored. Only unlink the private claim
/// because the old name may already be in use. BSD `link` follows symlinks, so recreate them.
const BSD_MOVE: &str = concat!(
    // A case-only rename can name the source directory twice. Never remove it first.
    r#"nrename() { perl -MEnglish -e "rename(\$ARGV[0],\$ARGV[1]) or die qq(\$OS_ERROR\n)" -- "$1" "$2"; }; "#,
    r#"ninstall_new() { if ndir "$1"; then mkdir -m 700 -- "$2" || return 1; "#,
    r#"nrename "$1" "$2" && return; rmdir -- "$2"; return 1; fi; "#,
    r#"nmd=$(mktemp -d "${1%/*}/.ned-move.XXXXXXXX") || return 1; "#,
    r#"perl -MEnglish -e "my (\$src, \$dst, \$dir) = @ARGV; my \$claim = qq(\$dir/entry); "#,
    r#"my \$bsd = \$OSNAME =~ /bsd|darwin|dragonfly/; "#,
    r#"sub put { my (\$from, \$to) = @_; if (\$bsd && -l \$from) { my \$t = readlink(\$from); "#,
    r#"return defined(\$t) && symlink(\$t, \$to) } return link(\$from, \$to) } "#,
    r#"put(\$src, qq(\$dir/trial)) or do { my \$e = \$OS_ERROR; rmdir(\$dir); die qq(\$e\n) }; "#,
    r#"unlink(qq(\$dir/trial)) or die qq(\$OS_ERROR\n); "#,
    r#"rename(\$src, \$claim) or do { my \$e = \$OS_ERROR; rmdir(\$dir); die qq(\$e\n) }; "#,
    r#"unless (put(\$claim, \$dst)) { my \$e = \$OS_ERROR; "#,
    r#"put(\$claim, \$src) or die qq(\$e. Original at \$claim\n); unlink(\$claim); rmdir(\$dir); die qq(\$e\n) } "#,
    r#"unlink(\$claim) or die qq(\$OS_ERROR\n); rmdir(\$dir)" -- "$1" "$2" "$nmd" || "#,
    r#"{ rmdir -- "$nmd" 2>/dev/null; return 1; }; }; "#,
    // POSIX `ls` omits the device number needed to rule out a cross-device move.
    r#"ncross() { fail "Cannot move across file systems on this host: copy it, then delete the original"; }; "#,
    r#"nfs() { ndev "$1" 2>/dev/null || "#,
    r#"perl -MEnglish -e "my @s = lstat(\$ARGV[0]) or die qq(\$OS_ERROR\n); print \$s[0]" -- "$1"; }; "#,
    r#"nmove_new() { if npresent "$2"; then fail "File exists"; fi; "#,
    r#"srcdev=$(nfs "$1") && dstdev=$(nfs "${2%/*}/") || return 1; "#,
    r#"[ "$srcdev" = "$dstdev" ] || { ncross; return; }; ninstall_new "$1" "$2"; }; "#,
    r#"nmv() { if ndir "$2"; then ndir "$1" || fail "Is a directory"; "#,
    r#"srcdev=$(nfs "$1") && dstdev=$(nfs "${2%/*}/") || return 1; "#,
    r#"[ "$srcdev" = "$dstdev" ] || { ncross; return; }; nrename "$1" "$2"; "#,
    r#"else mv -fh -- "$1" "$2"; fi; }; "#,
);
/// `mv` may copy or skip an occupied destination. Call the host's exclusive rename instead.
/// This travels as one encoded argument of `login_line`. With no paths it only checks for the call.
const RENAME_ONCE: &str = r#"import ctypes, os, stat, sys
lib = ctypes.CDLL(None, use_errno=True)
if sys.platform == "linux" and hasattr(lib, "renameat2"):
    rename, exclusive = lib.renameat2, 1  # RENAME_NOREPLACE
elif sys.platform == "darwin" and hasattr(lib, "renameatx_np"):
    rename, exclusive = lib.renameatx_np, 4  # RENAME_EXCL
else:
    sys.exit("No exclusive rename")
if len(sys.argv) == 1:
    sys.exit(0)

def entry(path, make):
    parts = os.fsencode(path).split(b"/")
    if parts[0] or not parts[-1] or b".." in parts:
        sys.exit("Invalid path")
    flags = getattr(os, "O_PATH", os.O_RDONLY) | os.O_DIRECTORY | os.O_NOFOLLOW
    parent = os.open(b"/", flags)
    for part in filter(None, parts[1:-1]):
        try:
            child = os.open(part, flags, dir_fd=parent)
        except FileNotFoundError:
            if not make:
                raise
            os.mkdir(part, dir_fd=parent)
            child = os.open(part, flags, dir_fd=parent)
        os.close(parent)
        parent = child
    return parent, parts[-1]

try:
    src, old = entry(sys.argv[1], False)
    dst, new = entry(sys.argv[2], True)
    info = os.stat(old, dir_fd=src, follow_symlinks=False)
    kind, identity, size = sys.argv[3:]
    same = stat.S_ISDIR(info.st_mode) if kind == "d" else stat.S_ISREG(info.st_mode) and info.st_size == int(size)
    if not same or identity != "-" and identity != "%d:%d" % (info.st_dev, info.st_ino):
        sys.exit("it changed meanwhile")
    if rename(src, old, dst, new, exclusive):
        sys.exit(os.strerror(ctypes.get_errno()))
except OSError as err:
    sys.exit(err.strerror)
"#;

const CAN_RENAME: &str = r#"python3 -I -S -c "$2" 2>/dev/null || fail "the host cannot rename without replacing (needs Python 3 and an exclusive rename)""#;

/// Enter each directory in turn. Work on the final name relative to that directory so changing
/// its parent later cannot redirect a creation or removal.
const DIRECT: &str = concat!(
    r#"ndirect() { unset CDPATH; cd -P / || exit 1; here=; rest=${1#/}; while [ -n "$rest" ]; do "#,
    r#"part=${rest%%/*}; case "$rest" in */*) rest=${rest#*/};; *) rest=;; esac; "#,
    r#"case "$part" in ..) fail "Invalid path";; ""|.) continue;; esac; "#,
    r#"if [ "$2" = make ]; then [ -e "./$part" ] || mkdir -- "./$part" || exit 1; fi; "#,
    r#"if [ -L "./$part" ]; then fail "it is a symbolic link"; fi; cd -P "./$part" || exit 1; "#,
    r#"here=$here/$part; [ "$PWD" = "$here" ] || fail "it changed meanwhile"; done; }; "#,
);

const BSD_LINK: &str = concat!(
    r#"nsymlink() { if ndir "$2"; then fail "File exists"; fi; ln -sn -- "$1" "$2"; }; "#,
    r#"nlink() { if ndir "$2"; then fail "File exists"; fi; ln -n -- "$1" "$2"; }; "#,
);
const BSD_COPY: &str = concat!(
    r#"ncp() { f=; [ -z "$1" ] || f=-$1; s=$2; if ndir "$2"; then s=$2/; "#,
    r#"elif ndir "$3"; then fail "Is a directory"; fi; cp $f -- "$s" "$3"; }; "#,
);
// Supply the record terminator ourselves. macOS readlink adds none to a path ending in a newline.
const READLINK_REAL: &str = concat!(
    r#"nreal() { if [ -e "$1" ]; then readlink -fn -- "$1" && printf "\n"; "#,
    r#"else nexists "$1" || return 1; fail "No such file or directory"; fi; }; "#,
);
const REALPATH: &str = concat!(
    r#"nreal() { command -v realpath > /dev/null || fail "Function not implemented"; "#,
    r#"realpath -- "$1"; }; "#,
);
const SYNC_FILE: &str = concat!(
    r#"nsync() { perl -MIO::Handle -MEnglish -e "my \$fh; sysopen(\$fh, \$ARGV[0], 0) && "#,
    r#"\$fh->sync or die qq(fsync: \$ARGV[0]: \$OS_ERROR\n)" -- "$1"; }; "#,
    // A move or backup needs the new name on disk before giving up its source.
    r#"nsync_parent() { why=$(nsync "${1%/*}/" 2>&1) || "#,
    r#"fail "Wrote $1 but could not sync its folder ($why). Kept the source."; }; "#,
);
const NO_SYNC: &str = concat!(
    "nsync() { :; }; ",
    r#"nsync_parent() { fail "Wrote $1 but this host cannot sync its folder. Kept the source."; }; "#,
);

const READ: &str = "cat -- \"$1\"";

const READ_HEAD: &str = "head -c \"$2\" -- \"$1\"";

/// POSIX `dd` counts whole blocks. `read_at` trims the result to the requested byte range.
const READ_AT: &str = concat!(
    r#"if [ "$4" = 0 ]; then exec head -c 0 -- "$1"; fi; "#,
    r#"exec 3>&1; report=$(dd if="$1" bs="$2" skip="$3" count="$4" 2>&1 >&3) || "#,
    r#"{ printf "%s\n" "$report" | head -n 1 >&2; exit 1; }"#
);

const WRITABLE: &str = concat!(
    "nexists \"$1\" || exit 1; ",
    "if [ -w \"$1\" ]; then printf y; else printf n; fi"
);

const CANONICALIZE: &str = "nreal \"$1\"";

/// `$1` counts user IDs before the group IDs. Keep an empty field for unknown names.
/// macOS lacks `getent` and lists only system accounts in `/etc/passwd`.
const OWNER_NAMES: &str = concat!(
    "k=$1; shift; i=0; for id do i=$((i+1)); ",
    "if [ $i -le $k ]; then db=passwd; ds=user; key=uid; else db=group; ds=group; key=gid; fi; ",
    "n=$( { getent $db \"$id\" || grep \"^[^:]*:[^:]*:$id:\" /etc/$db; } 2>/dev/null ",
    "| head -n 1 | cut -d: -f1); ",
    "[ -n \"$n\" ] || n=$(dscacheutil -q $ds -a $key \"$id\" 2>/dev/null | sed -n \"s/^name: //p\" | head -n 1); ",
    "printf \"%s\\0\" \"$n\"; done"
);

const FREE_SPACE: &str = "df -Pk -- \"$1\" | tail -n 1";

/// Use physical directories so `..` after a link resolves on the target side.
/// Never create missing directories through an intermediate link or before `.` or `..`.
const RESOLVE: &str = concat!(
    r#"nhop() { hops=$((hops+1)); [ "$hops" -le 40 ] || fail "Too many levels of symbolic links"; "#,
    r#"nfacts "$1" || exit 1; owner=$xu; nfacts . || exit 1; if [ "$xs" = 1 ]; then "#,
    r#"case " 0 $xu $(id -u) " in *" $owner "*) ;; "#,
    r#"*) fail "Not following ${1#./}: a link another user owns in a shared directory";; esac; fi; "#,
    // Keep the target's own trailing newlines through shell command substitution.
    r#"l=$(readlink -n -- "$1" && printf .) || exit 1; l=${l%.}; "#,
    r#"[ -n "$l" ] || fail "No such file or directory"; }; "#,
    r#"nresolve() { rest=$1; hops=0; inner=0; leaf=; kind=; while :; do "#,
    r#"case $rest in /*) cd -P / || exit 1;; esac; "#,
    r#"while :; do case $rest in /*) rest=${rest#/};; *) break;; esac; done; "#,
    r#"if [ "$inner" = 1 ] && [ "$rest" = "$tail" ]; then inner=0; fi; "#,
    r#"[ -n "$rest" ] || fail "Is a directory"; "#,
    r#"comp=${rest%%/*}; more=; slash=0; case $rest in */*) slash=1; more=${rest#*/};; esac; "#,
    r#"while :; do case $more in /*) more=${more#/};; *) break;; esac; done; "#,
    r#"if [ "$slash" = 0 ]; then case $comp in .|..) fail "Is a directory";; esac; "#,
    r#"if npresent "./$comp" && [ "$nk" = l ]; then [ "$no_follow" = 0 ] || nother; "#,
    r#"nhop "./$comp"; rest=$l; continue; fi; "#,
    r#"leaf=$comp; kind=$nk; return 0; fi; "#,
    r#"if [ -L "./$comp" ]; then nhop "./$comp"; "#,
    r#"if [ "$inner" = 0 ]; then inner=1; tail=$more; fi; rest=$l/$more; continue; fi; "#,
    r#"if cd -P -- "./$comp" 2>/dev/null; then rest=$more; continue; fi; "#,
    r#"if npresent "./$comp"; then if [ "$nk" = d ]; then fail "Permission denied"; fi; "#,
    r#"fail "Not a directory"; fi; "#,
    r#"case /$more/ in */./*|*/../*) fail "No such file or directory";; esac; "#,
    r#"if [ "$make" = 1 ] && [ "$inner" = 0 ] && [ -n "$more" ]; then "#,
    r#"mkdir -- "./$comp" && cd -P -- "./$comp" || exit 1; rest=$more; continue; fi; "#,
    r#"fail "No such file or directory"; done; }; "#,
);

/// Recheck both the name and the open descriptor after copying the old bytes, just before
/// writing in place. Kernel files with unreliable sizes cannot supply a safety copy.
const OVERWRITE: &str = concat!(
    r#"nover() { perl -Mstrict -MIO::Handle -MEnglish -MFcntl=:DEFAULT -e ""#,
    r#"my (\$leaf, \$from, \$copy, \$id, \$links, \$size, \$time) = @ARGV; my \$kept = q(); "#,
    // Without the module the modification times are in whole seconds.
    r#"my \$fine = eval { require Time::HiRes; 1 }; "#,
    r#"sub bad { die qq(\$_[0]\$kept\n) } "#,
    r#"sub pour { my (\$in, \$out) = @_; my \$all = 0; while (1) { my \$n = sysread(\$in, my \$buf, 65536); "#,
    r#"defined(\$n) or bad(\$OS_ERROR); return \$all unless \$n; \$all += \$n; my \$at = 0; while (\$at < \$n) { "#,
    r#"my \$w = syswrite(\$out, \$buf, \$n - \$at, \$at); defined(\$w) or bad(\$OS_ERROR); \$at += \$w } } } "#,
    r#"sub same { my (\$one, \$two) = @_; while (1) { "#,
    r#"my \$n = sysread(\$one, my \$x, 65536); defined(\$n) or bad(\$OS_ERROR); "#,
    r#"my \$m = sysread(\$two, my \$y, 65536); defined(\$m) or bad(\$OS_ERROR); "#,
    r#"return 0 unless \$n == \$m && \$x eq \$y; return 1 unless \$n } } "#,
    r#"sysopen(my \$file, \$leaf, O_RDWR | O_NOFOLLOW | O_NONBLOCK) or bad(\$OS_ERROR); "#,
    r#"sub check { my @name = lstat(\$leaf); my @now = \$fine ? Time::HiRes::stat(\$file) : stat(\$file); "#,
    r#"my \$now = qq(\$now[0]:\$now[1]); -f \$file && qq(\$name[0]:\$name[1]) eq \$now "#,
    r#"&& (\$id eq q(-) || \$id eq \$now) && \$now[3] == \$links && \$now[7] == \$size && (\$time eq q() "#,
    r#"|| abs(\$now[9] - \$time) < (\$fine && \$time =~ /[.]/ ? 0.000001 : 1)) "#,
    r#"or bad(q(the file changed on disk)) } check(); "#,
    r#"sysopen(my \$old, qq(\$copy.part), O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW, 0600) or bad(\$OS_ERROR); "#,
    r#"my \$held = pour(\$file, \$old); \$old->sync && close(\$old) && rename(qq(\$copy.part), \$copy) or bad(\$OS_ERROR); "#,
    r#"my \$dir = \$copy; \$dir =~ s{/[^/]*\z}{}; "#,
    r#"my \$at; sysopen(\$at, \$dir, O_RDONLY) && \$at->sync or bad(\$OS_ERROR); "#,
    r#"sysopen(my \$new, \$from, O_RDONLY) && sysseek(\$file, 0, 0) or bad(\$OS_ERROR); "#,
    r#"eval { if (length \$ARGV[7]) { sysopen(my \$prior, \$ARGV[7], O_RDONLY) or bad(\$OS_ERROR); "#,
    r#"same(\$prior, \$file) or bad(q(the file changed on disk)); sysseek(\$file, 0, 0) or bad(\$OS_ERROR) } "#,
    r#"check(); 1 } or do { my \$why = \$EVAL_ERROR; unlink(\$copy); die \$why }; "#,
    r#"my \$kernel = \$held == \$size ? 0 : 1; \$kernel ? unlink(\$copy) : (\$kept = qq(; the old text is at \$copy)); "#,
    r#"pour(\$new, \$file); truncate(\$file, (-s \$new) || 0) or \$kernel or bad(\$OS_ERROR); "#,
    // 22 is EINVAL everywhere.
    r#"\$file->sync or \$kernel ||= \$OS_ERROR == 22 or bad(\$OS_ERROR); "#,
    r#"unless (\$kernel) { sysseek(\$file, 0, 0) && sysseek(\$new, 0, 0) or bad(\$OS_ERROR); "#,
    r#"same(\$new, \$file) || (sysseek(\$file, 0, 0) && sysread(\$file, my \$one, 1) && (-s \$file || 0) == 0) "#,
    r#"or bad(q(another program wrote to the file during the save)) } "#,
    r#"unlink(\$copy)" -- "$@"; }; "#,
);

/// Without Perl, `nsame` checks by name and the write is unsynced.
const PLAIN_OVERWRITE: &str = concat!(
    r#"nover() { (set -C; umask 077; cat -- "$1" > "$3.part") && cmp -s -- "$1" "$3.part" "#,
    r#"&& mv -f -- "$3.part" "$3" || return 1; (nsame) || { rm -f -- "$3"; return 1; }; "#,
    r#"kept="; the old text is at $3"; kernel=; "#,
    r#"[ "$(nsize "$3")" = "$6" ] || { kernel=1; kept=; rm -f -- "$3"; }; "#,
    // Redirection could follow a link installed after nsame. Ask the kernel to enforce
    // the entry check on open, or fail without truncating anything on hosts lacking it.
    r#"said=$( { if [ "$no_follow" = 1 ]; then dd if="$2" of="$1" bs=65536 oflag=nofollow conv=nocreat; "#,
    r#"else cat -- "$2" > "$1"; fi; } 2>&1) || fail "${said:-cannot write}$kept"; [ -z "$kernel" ] || return 0; "#,
    r#"nfacts "$1" && [ "${xid:--}" = "$4" ] && { cmp -s -- "$2" "$1" "#,
    r#"|| { [ "$xz" = 0 ] && [ "$(head -c 1 -- "$1" | wc -c)" -gt 0 ]; }; } "#,
    r#"|| fail "another program wrote to the file during the save; the old text is at $3"; rm -f -- "$3"; }; "#,
);

/// Without GNU `cp`, rely on `ls` markers for ACLs and extended attributes. Ignore macOS
/// provenance and last-use metadata. BusyBox may expose no markers at all.
const KEEP_ATTRIBUTES: &str = concat!(
    r#"nmark() { mk=$(ls -ld -- "$1") || return 1; mk=${mk#??????????}; mk=${mk%"${mk#?}"}; "#,
    r#"if [ "$mk" = @ ] && names=$(xattr -- "$1") && [ "$(ls -lde -- "$1" | wc -l)" -eq 1 ] "#,
    r#"&& [ -z "$(printf "%s\n" "$names" | grep -vx -e com.apple.provenance "#,
    r#"-e "com.apple.lastuseddate#PS")" ]; then mk=" "; fi; }; "#,
    r#"nkeeps() { cp --attributes-only --preserve=mode,xattr -- "$1" "$2" 2>/dev/null; copied=$?; "#,
    // The new file can also have an access list of its directory's that the old one has not.
    r#"nmark "$1" || return 1; mine=$mk; nmark "$2" && [ "$mk" = "$mine" ] || return 1; "#,
    r#"[ "$copied" = 0 ] && return 0; [ "$mine" = " " ] || return 1; "#,
    r#"case $(cp --help 2>&1) in *attributes-only*) return 1;; esac; }; "#,
);

/// `$1`–`$7` give the path, mkdir flag, mode, byte count, expectation, safety copy and replace flag.
/// `$8`–`${11}` carry the revision. `${12}` counts old bytes prefixed to stdin for comparison
/// on the host after transfer and just before publication. `${13}` forbids a final link.
/// `${14}` limits new files before the host applies its umask.
/// A dropped connection looks like EOF to `cat`. Verify the size before changing the target
/// and ignore hangups once an in-place write begins.
/// Report the safety copy before overwriting. The last `=` record supplies the metadata
/// if a failed rename falls back to an in-place write. `sure` ties them to the sent bytes.
const SAVE: &str = concat!(
    r#"nother() { fail "the file changed on disk"; }; "#,
    r#"unset CDPATH; make=$2; no_follow=${13}; case $5 in absent|any) ;; *) make=0;; esac; nresolve "$1"; "#,
    r#"want=$5; wid=$8; wlinks=$9; wsize=${10}; wtime=${11}; prior_len=${12}; seen=; prior=; "#,
    r#"case $5$kind in absent) ;; absent*) fail "File exists";; any*) ;; *) [ -n "$kind" ] || nother;; esac; "#,
    r#"if [ "$kind" = d ]; then fail "Is a directory"; fi; "#,
    r#"ntold() { printf "=\0"; nstat "$1" || exit 1; }; "#,
    r#"nis() { [ "$1" = - ] || [ -z "$2" ] || [ "$1" = "$2" ]; }; "#,
    // Even with `any`, the name may have changed hands during the transfer.
    r#"nsame() { nfacts "./$leaf" || { npresent "./$leaf" && exit 1; nother; }; "#,
    r#"[ "$no_follow" = 0 ] || [ "$xk" = f ] || nother; "#,
    r#"[ "${seen:=$xk $xid $xn}" = "$xk $xid $xn" ] || nother; "#,
    r#"if [ "$want" = present ]; then nis "$wid" "$xid" || nother; "#,
    // Without the old bytes, require a matching inode or fractional mtime.
    r#"if [ -z "$prior_len" ] && { [ "$wid" = - ] || [ -z "$xid" ]; }; then "#,
    r#"case $xt in ""|*.000000000) nother;; esac; [ "$wtime" = "$xt" ] || nother; fi; "#,
    r#"if [ "$xk" = f ]; then nis "$wlinks" "$xn" && nis "$wsize" "$xz" && nis "$wtime" "$xt" || nother; "#,
    r#"fi; fi; if [ -n "$prior" ]; then [ "$xk" = f ] && cmp -s -- "$prior" "./$leaf" || nother; fi; }; "#,
    r#"[ -z "$prior_len" ] || [ "$kind" = f ] || nother; "#,
    r#"[ -z "$kind" ] || nsame; "#,
    r#"nheld() { sure=; if nfacts "./$leaf" && [ "$xid" = "$written" ] && cmp -s -- "$tmp" "./$leaf"; "#,
    r#"then sure=1; fi; }; "#,
    r#"room=; sure=1; how=replace; [ -n "$kind" ] || how=create; "#,
    r#"if [ -w . ] && [ -x . ]; then b=./.save.tmp.ned.$$; tmp=$b; i=0; "#,
    r#"while [ "$tmp" = "./$leaf" ] || npresent "$tmp"; do i=$((i+1)); "#,
    r#"[ "$i" -lt 100 ] || fail "File exists"; tmp=$b.$i; done; "#,
    r#"else if [ -z "$kind" ]; then fail "Permission denied"; fi; "#,
    r#"[ "$kind" = f ] || fail "not a regular file"; [ -w "./$leaf" ] || fail "Permission denied"; "#,
    r#"how=inplace; room=$(mktemp -d /var/tmp/ned-save.XXXXXXXX) || exit 1; tmp=$room/text; fi; "#,
    r#"(set -C; umask 077; : > "$tmp") || exit 1; "#,
    r#"nroom() { if [ -n "$room" ]; then rm -f -- "$room/input" "$room/old"; rmdir -- "$room"; fi; }; "#,
    r#"nclean() { rm -f -- "$tmp"; nroom; }; trap nclean EXIT; "#,
    r#"if [ -n "$prior_len" ]; then [ -n "$room" ] || room=$(mktemp -d /var/tmp/ned-save.XXXXXXXX) || exit 1; "#,
    r#"prior=$room/old; cat > "$room/input" || exit 1; "#,
    r#"[ "$(nsize "$room/input")" = "$(($4 + prior_len))" ] || fail "the connection dropped during the save"; "#,
    r#"head -c "$prior_len" "$room/input" > "$prior" && tail -c "$4" "$room/input" > "$tmp" || exit 1; "#,
    r#"rm -f -- "$room/input"; else cat > "$tmp" || exit 1; fi; size=$(nsize "$tmp") || exit 1; "#,
    r#"[ "$size" = "$4" ] || fail "the connection dropped during the save"; "#,
    r#"if [ "$how" = create ]; then "#,
    r#"if [ "$3" = - ]; then u=$(umask); chmod -- "$(printf %o $(( ${14} & ~u )))" "$tmp"; "#,
    r#"else chmod -- "$3" "$tmp"; fi || exit 1; "#,
    r#"else nsame; fi; "#,
    r#"if [ "$how" = replace ]; then links=$xn; own=$xu:$xg; group=$xg; mode=$xm; nfacts "$tmp" || exit 1; "#,
    r#"[ "$own" = "$xu:$xg" ] || chown "$own" "$tmp" 2>/dev/null || chgrp "$group" "$tmp" 2>/dev/null; "#,
    r#"kept=; if [ "$kind" = f ] && [ -r "./$leaf" ] && { [ "$links" = 1 ] || [ "$7" = 1 ]; } "#,
    r#"&& nkeeps "./$leaf" "$tmp"; then kept=1; fi; "#,
    r#"nmode "./$leaf" "$tmp" && nfacts "$tmp" && [ "$xz" = "$4" ] || exit 1; "#,
    // Replacing the file could break hard links or lose ownership, permissions or attributes.
    r#"if [ "$kind" = f ] && [ "$7" = 0 ] && [ -r "./$leaf" ]; then "#,
    r#"[ "$kept $links $own $mode" = "1 1 $xu:$xg $xm" ] || how=inplace; fi; fi; "#,
    r#"if [ "$how" = replace ] || [ "$how" = create ]; then "#,
    r#"nsync "$tmp" && nfacts "$tmp" || exit 1; written=$xid; ntold "$tmp"; "#,
    r#"if [ "$how" = replace ]; then nsame; if why=$(nmv "$tmp" "./$leaf" 2>&1); then nroom; "#,
    // A file mount has a different mount id from the stage, even on the same device.
    r#"else case $why in *"esource busy"|*"esource busy (os error 16)") ;; *) fail "$why";; esac; "#,
    r#"nsame; [ "$kind" = f ] && [ "$links" = 1 ] && [ -n "$xid" ] && [ -r "./$leaf" ] || fail "$why"; "#,
    r#"nmount() { sed -n "s/^mnt_id://p" /proc/self/fdinfo/3 3< "$1"; }; "#,
    r#"stage=$(nmount "$tmp") && target=$(nmount "./$leaf") && [ -n "$stage" ] && [ -n "$target" ] "#,
    r#"|| fail "$why"; [ "$stage" = "$target" ] && fail "$why"; how=inplace; fi; "#,
    r#"elif why=$(ninstall_new "$tmp" "./$leaf" 2>&1); then :; "#,
    r#"elif npresent "./$leaf"; then fail "File exists"; "#,
    // Without hard links or Perl, write through the descriptor that claimed the name.
    // On failure leave the file alone because the name may already belong to another writer.
    r#"else said=$( (set -C; umask 077; { printf made; cat -- "$tmp" >&3; } 3> "./$leaf") 2>&1) "#,
    r#"&& [ "$said" = made ] || case $said in made*) said=${said#made}; "#,
    r#"fail "${said:-cannot write}: the file holds a part of the text";; "#,
    r#"*) if npresent "./$leaf"; then fail "File exists"; fi; fail "$why";; esac; "#,
    r#"cmp -s -- "$tmp" "./$leaf" && nmode "$tmp" "./$leaf"; nsync "./$leaf" && nfacts "./$leaf" || exit 1; "#,
    r#"written=$xid; ntold "./$leaf"; nheld; nclean; fi; fi; "#,
    r#"if [ "$how" = inplace ]; then trap "" HUP; nsame; "#,
    r#"[ "$no_follow" = 0 ] || [ "$7" = 0 ] || [ "$xn" = 1 ] || fail "Permission denied"; "#,
    r#"id=${xid:--}; is=$xn; big=$xz; last=$xr; had=$xm; bits=$(nbits "./$leaf"); "#,
    r#"if [ -r "./$leaf" ]; then copies=/var/tmp/ned-save-copies.$(id -u); "#,
    r#"mkdir -m 700 -- "$copies" 2>/dev/null; nfacts "$copies" && [ "$xk$xu" = "d$(id -u)" ] "#,
    r#"|| fail "cannot keep a safety copy in $copies"; printf "copy\0%s\0" "$copies/$6"; "#,
    r#"copy=$copies/$6; said=$(nover "./$leaf" "$tmp" "$copy" "$id" "$is" "$big" "$last" "$prior" 2>&1) || { "#,
    // A step that was killed says nothing of the copy it left.
    r#"said=${said:-the write in place failed with status $?}; case $said in *"$copy"*) ;; *) "#,
    r#"if [ -e "$copy" ]; then said="$said; the old text is at $copy"; fi;; esac; fail "$said"; }; "#,
    r#"else [ "$xn" = 1 ] || fail "it has several names and cannot be read for a safety copy"; "#,
    // A file that cannot be read cannot be opened for the sync either.
    r#"[ "$no_follow" = 0 ] || nother; cat -- "$tmp" > "./$leaf" || exit 1; fi; "#,
    // The write takes the set-id bits off.
    r#"if nfacts "./$leaf" && [ "${xid:--}" = "$id" ]; then "#,
    r#"[ "$xm" = "$had" ] || chmod -- "$bits" "./$leaf" 2>/dev/null; fi; "#,
    r#"written=${id#-}; ntold "./$leaf"; nheld; "#,
    r#"else trap - EXIT; nsync . || :; fi; "#,
    // Resolve the original path again in case a link changed while we wrote the file.
    r#"here=$(pwd -P; printf .); here=${here%?.}/$leaf; "#,
    // Without file IDs, compare physical paths.
    r#"now=$( (make=0; nresolve "$1"; if [ -z "$kind" ]; then printf removed; "#,
    r#"elif [ -n "$written" ]; then nfacts "./$leaf" && printf %s "$xid"; "#,
    r#"else pwd -P; printf %s "/$leaf"; fi) 2>/dev/null); "#,
    r#"if [ -z "$written" ]; then written=$(pwd -P; printf %s "/$leaf"); fi; real=; "#,
    r#"if [ "$now" = "$written" ]; then real=$(nreal "$1" 2>/dev/null && printf .); real=${real%?.}; "#,
    r#"elif npresent "./$leaf" && nfacts "./$leaf" && { [ -z "$xid" ] || [ "$xid" = "$written" ]; }; "#,
    r#"then how=astray; [ "$now" = removed ] && how=removed; real=$here; fi; "#,
    r#"printf "%s\0%s\0%s\0" "$how" "$sure" "$real""#,
);

/// `$4` selects exclusive creation (`new`), replacement with parent creation (`replace`),
/// or a copy preserving file mode (`over`). Replace the link itself.
const WRITE_STAGED: &str = concat!(
    r#"d=${1%/*}; [ -n "$d" ] || d=/; "#,
    r#"if [ "$4" = replace ]; then mkdir -p -- "$d" || exit 1; fi; "#,
    r#"tmp=$(mktemp "$d/.ned-copy.XXXXXXXX") || exit 1; "#,
    r#"nclean() { rm -f -- "$tmp"; }; trap nclean EXIT; "#,
    r#"cat > "$tmp" && size=$(nsize "$tmp") && [ "$size" = "$2" ] || exit 1; "#,
    r#"if [ "$4" = over ] && npresent "$1" && [ "$nk" = f ]; then nmode "$1" "$tmp"; else "#,
    r#"mode=$3; if [ "$mode" = - ]; then u=$(umask); mode=$(printf %o $(( 0666 & ~u ))); fi; "#,
    r#"chmod -- "$mode" "$tmp"; fi && nsync "$tmp" || exit 1; "#,
    r#"if [ "$4" = new ]; then nmove_new "$tmp" "$1"; else nmv "$tmp" "$1"; fi || exit 1; "#,
    r#"trap - EXIT; if [ "$4" = new ]; then nsync_parent "$1"; else nsync "$d" || :; fi"#,
);

const RENAME: &str = "nmv \"$1\" \"$2\"";

/// `$3` holds `cp` flags, `$4` allows replacement and `$5` allows directories.
/// Stage before renaming because `cp` can truncate the destination or follow a symlink.
/// Defer Finder locks and restrictive directory modes until the rename succeeds.
const COPY: &str = concat!(
    r#"kind=$(nkind "$1") || exit 1; flags=$3; "#,
    r#"if [ "$5" = 0 ] && [ "$kind" = d ]; then fail "Is a directory"; fi; "#,
    r#"if npresent "$2" && [ "$4" = 0 ]; then fail "File exists"; fi; "#,
    r#"nunlock() { command -v chflags >/dev/null 2>&1 || return 0; "#,
    r#"find "$copydir" -exec chflags -h nouchg,nouappnd {} +; }; "#,
    r#"ncleancopy() { [ -n "$copydir" ] || return 0; "#,
    r#"{ nunlock; find "$copydir" -type d -exec chmod u+rwx {} ";"; } 2>/dev/null; rm -rf -- "$copydir" || "#,
    r#"echo "An unfinished copy is left at $copydir" >&2; }; copydir=; trap ncleancopy EXIT; "#,
    // `cp -p` copies the locks. A `find` that cannot tell them (GNU's on a Mac) leaves them alone.
    r#"locks=; case $flags in *p*) if command -v chflags && find "$1" -prune -flags -uchg; then locks=1; fi;; "#,
    r#"esac >/dev/null 2>&1; "#,
    r#"nlock() { [ -n "$locks" ] || return 0; for l in uchg uappnd; do "#,
    r#"find "$1" -flags -$l -exec /bin/sh -c "from=\${1%/}; to=\$2; l=\$3; shift 3; for f do t=\$to\${f#\"\$from\"}; "#,
    r#"if [ -e \"\$t\" ] || [ -L \"\$t\" ]; then chflags -h \$l \"\$t\" || exit 1; fi; done" "#,
    r#"sh "$1" "$2" $l {} + || return 1; done; }; "#,
    r#"nstage() { copydir=$(mktemp -d "$1/.ned-copy.XXXXXXXX") || exit 1; }; "#,
    r#"nstaged() { rmdir -- "$copydir" || exit 1; copydir=; }; "#,
    // Check conflicts before merging. Globbing alone makes unreadable directories look empty.
    r#"nmergeable() { find "$1" -exec /bin/sh -c "from=\${1%/}; to=\$2; shift 2; "#,
    r#"for f do t=\$to\${f#\"\$from\"}; "#,
    // Reject overlapping merges before writing back into the source tree.
    r#"if [ -L \"\$f\" ]; then fd=; elif [ -d \"\$f\" ]; then fd=1; else fd=; fi; "#,
    r#"if [ -L \"\$t\" ]; then td=; elif [ -d \"\$t\" ]; then td=1; else td=; fi; "#,
    r#"if { [ -n \"\$fd\" ] && [ \"\$f\" -ef \"\$to\" ]; } || "#,
    r#"{ [ -n \"\$td\" ] && [ \"\$t\" -ef \"\$from\" ]; }; then echo \"cannot copy a directory into itself\" >&2; exit 1; fi; "#,
    r#"[ -e \"\$t\" ] || [ -L \"\$t\" ] || continue; "#,
    r#"[ \"\$fd\" = \"\$td\" ] && continue; if [ -n \"\$fd\" ]; then is=\"is not\"; else is=is; fi; "#,
    r#"printf \"%s exists and %s a directory\n\" \"\$t\" \"\$is\" >&2; exit 1; done" sh "$1" "$2" {} +; }; "#,
    r#"nput() { [ "$#" -gt 0 ] || return 0; nstage "$dst"; cp "-$flags" -- "$@" "$copydir/" || exit 1; "#,
    r#"[ -z "$locks" ] || nunlock || exit 1; "#,
    r#"for f do shift; set -- "$@" "$copydir/${f##*/}"; done; mv -f -- "$@" "$dst/" || exit 1; nstaged; }; "#,
    r#"nmerge() { if [ -L "$2" ]; then fail "$2 exists and is not a directory"; fi; "#,
    r#"for e in "$1"/* "$1"/.?*; do "#,
    r#"if [ "${e##*/}" = .. ] || [ -L "$e" ]; then continue; fi; [ -d "$e" ] || continue; "#,
    r#"if [ -d "$2/${e##*/}" ]; then nmerge "$e" "$2/${e##*/}"; continue; fi; "#,
    // Keep new directories private until they get the source mode.
    r#"case $flags in *p*) mkdir -m 700 -- "$2/${e##*/}";; *) mkdir -- "$2/${e##*/}";; esac && "#,
    r#"ncp "$flags" "$e" "$2/${e##*/}" || exit 1; done; "#,
    r#"src=$1; dst=$2; set --; for e in "$src"/* "$src"/.?*; do "#,
    r#"if [ -L "$e" ]; then :; elif [ -d "$e" ]; then continue; else [ -e "$e" ] || continue; fi; "#,
    r#"set -- "$@" "$e"; if [ "$#" -ge 100 ]; then nput "$@"; set --; fi; done; nput "$@"; "#,
    r#"case $flags in *p*) touch -r "$src" -- "$dst" || exit 1;; esac; }; "#,
    r#"if [ "$4$kind$nk" = 1dd ]; then nmergeable "$1" "$2" || exit 1; nmerge "$1" "$2"; "#,
    r#"else nstage "${2%/*}"; ncp "$flags" "$1" "$copydir/entry" || exit 1; "#,
    r#"[ -z "$locks" ] || nunlock || exit 1; "#,
    // Moving a directory requires write access. Restore its mode through `.`
    // to avoid changing a replacement.
    r#"mode=; case $kind in d) [ -w "$copydir/entry" ] || { mode=$copydir/mode; mkdir -- "$mode" && "#,
    r#"nmode "$copydir/entry" "$mode" && chmod u+rwx "$copydir/entry" && cd -- "$copydir/entry" || exit 1; };; esac; "#,
    // A destination that was free before the copy may now belong to another writer.
    r#"if [ "$4" = 1 ]; then nmv "$copydir/entry" "$2"; else ninstall_new "$copydir/entry" "$2"; fi || exit 1; "#,
    r#"[ -z "$mode" ] || { nmode "$mode" . && rmdir -- "$mode" && cd /; } || exit 1; "#,
    r#"nstaged; fi; nlock "$1" "$2" || exit 1; nbytes "$2""#
);

// Restore a read-only directory through the working directory, even if its
// new name has already been taken by another entry.
const PUBLISH_STAGED: &str = concat!(
    r#"mode=; if ndir "$1"; then [ -w "$1" ] || { "#,
    r#"mode=$(nbits "$1") && chmod u+rwx -- "$1" && cd -- "$1" || exit 1; }; fi; "#,
    r#"nmove_new "$1" "$2" || exit 1; [ -z "$mode" ] || chmod -- "$mode" ."#,
);

const REMOVE_STAGE: &str = concat!(
    r#"rm -rf -- "$1" 2>/dev/null || { "#,
    r#"find "$1" -type d -exec chmod u+rwx {} \; && rm -rf -- "$1"; }"#,
);

const REMOVE: &str = concat!(
    r#"kind=$(nkind "$1") || exit 1; "#,
    r#"if [ "$kind" = d ]; then if [ "$2" = 1 ]; then rm -rf -- "$1"; else rmdir -- "$1"; fi; "#,
    r#"else rm -f -- "$1"; fi"#
);

/// Recheck the approved entry on the host because the connection may have reopened.
/// A directory keeps its identity when its contents change.
const KNOWN: &str = concat!(
    r#"nknown() { nfacts "$1" && [ "$xk" = "$2" ] && [ "${xid:--}" = "$3" ] || fail "it changed meanwhile"; "#,
    r#"if [ "$xk" = f ]; then if [ "$3" = - ]; then xt=$xr; fi; "#,
    r#"[ "$xz" = "$4" ] && { [ "$5" = - ] || [ "$xt" = "$5" ]; } || "#,
    r#"fail "it changed meanwhile"; fi; }; "#,
);

/// The entry can still change between the check and the start of `rm`.
const REMOVE_ENTRY: &str = concat!(
    r#"now=$(nid "$1") || exit 1; [ "$now" = "$2" ] || fail "this is no longer the entry you confirmed"; "#,
    r#"case $now in "d "*) rm -rf -- "$1";; *) rm -f -- "$1";; esac"#
);

const CREATE_DIR_ALL: &str = "mkdir -p -- \"$1\"";

const CREATE_FILE: &str = concat!(
    r#"if npresent "$1"; then fail "File exists"; fi; "#,
    r#"(set -C; : > "$1") || { if npresent "$1"; then fail "File exists"; fi; exit 1; }"#,
);

const SET_PERMISSIONS: &str = "chmod -- \"$2\" \"$1\"";

const SYMLINK: &str = "nsymlink \"$1\" \"$2\"";

const HARD_LINK: &str = "nlink \"$1\" \"$2\"";

#[cfg(all(test, unix))]
#[test]
fn a_remote_trash_record_failure_leaves_the_file_in_place() {
    let dir = crate::test_tools::Scratch::new("trash-write").unwrap();
    let file = dir.join("item");
    std::fs::write(&file, "kept").unwrap();
    let helpers = r#"nexists(){ test -f "$1"; }; npresent(){ test -e "$1"; }; nmv(){ mv "$1" "$2"; }; nid(){ echo f; }; printf(){ return 1; }; "#;
    let status = std::process::Command::new("/bin/sh")
        .env("XDG_DATA_HOME", &*dir)
        .arg("-c")
        .arg(format!("{helpers}{TRASH}"))
        .arg("sh")
        .arg(&file)
        .args(["f", "item", "item"])
        .status()
        .unwrap();
    assert!(!status.success());
    assert!(file.is_file());
    assert!(!dir.join("Trash/info/item.trashinfo").exists());
}

/// Both the file and its freedesktop.org trash record need a free name.
const TRASH: &str = concat!(
    r#"nexists "$1" || exit 1; "#,
    r#"tr=${XDG_DATA_HOME:-$HOME/.local/share}/Trash; mkdir -p -- "$tr/files" "$tr/info" || exit 1; "#,
    r#"b=$4; n=$b; i=0; "#,
    r#"until if npresent "$tr/files/$n"; then false; "#,
    r#"else (set -C; : > "$tr/info/$n.trashinfo") 2>/dev/null; fi; do i=$((i+1)); "#,
    r#"[ "$i" -lt 100 ] || fail "every trash name is taken"; n=$b.$i; done; "#,
    r#"printf "[Trash Info]\nPath=%s\nDeletionDate=%s\n" "$3" "$(date +%Y-%m-%dT%H:%M:%S)" "#,
    r#"> "$tr/info/$n.trashinfo" || { rm -f -- "$tr/info/$n.trashinfo"; exit 1; }; "#,
    r#"now=$(nid "$1") && [ "$now" = "$2" ] || { rm -f -- "$tr/info/$n.trashinfo"; "#,
    r#"fail "this is no longer the entry you confirmed"; }; "#,
    r#"nmv "$1" "$tr/files/$n" || { rm -f -- "$tr/info/$n.trashinfo"; exit 1; }"#
);

/// The file was published. A failed folder sync goes to the log.
fn log_unsynced(host: &str, stderr: &[u8]) {
    for line in String::from_utf8_lossy(stderr).lines() {
        if line.starts_with("fsync: ") {
            tracing::warn!(target: "ned_platform", "{host}: {line}");
        }
    }
}

fn ssh_error(host: &str, out: &Output) -> io::Error {
    let said = String::from_utf8_lossy(&out.stderr);
    if said.lines().any(|line| line == ASKPASS_UNANSWERED) {
        return io::Error::new(
            io::ErrorKind::NotConnected,
            format!("{host}: not connected: the question was not answered"),
        );
    }
    let last = said
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("the command failed");
    if out.status == ProcessExit::Code(SSH_FAILED) {
        return io::Error::new(io::ErrorKind::NotConnected, format!("{host}: {last}"));
    }
    error_of_words(last)
}

/// Requires `LC_ALL=C` on the host.
pub(super) fn error_of_words(said: &str) -> io::Error {
    const KINDS: [(&str, io::ErrorKind); 11] = [
        ("No such file or directory", io::ErrorKind::NotFound),
        ("Permission denied", io::ErrorKind::PermissionDenied),
        ("Operation not permitted", io::ErrorKind::PermissionDenied),
        ("File exists", io::ErrorKind::AlreadyExists),
        ("Is a directory", io::ErrorKind::IsADirectory),
        ("Not a directory", io::ErrorKind::NotADirectory),
        ("Directory not empty", io::ErrorKind::DirectoryNotEmpty),
        ("Read-only file system", io::ErrorKind::ReadOnlyFilesystem),
        ("No space left on device", io::ErrorKind::StorageFull),
        ("Invalid cross-device link", io::ErrorKind::CrossesDevices),
        ("Function not implemented", io::ErrorKind::Unsupported),
    ];
    // uutils appends Rust's numeric errno. Only match the final diagnostic, since a path
    // printed earlier on the same line can itself contain an error message.
    let diagnostic = said.trim_end();
    let diagnostic = diagnostic
        .rsplit_once(" (os error ")
        .filter(|(_, tail)| tail.strip_suffix(')').is_some_and(|n| n.parse::<i32>().is_ok()))
        .map_or(diagnostic, |(message, _)| message);
    match KINDS.iter().find(|(text, _)| diagnostic.ends_with(text)) {
        Some((text, kind)) => io::Error::new(*kind, *text),
        None => io::Error::other(said.to_owned()),
    }
}

fn split_last_field(fields: &[u8]) -> Option<(&[u8], &[u8])> {
    let at = fields.iter().rposition(|&b| b == 0)?;
    Some((&fields[..at], &fields[at + 1..]))
}

pub(super) fn unexpected(host: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{host} answered in a way ned cannot read"),
    )
}

/// The paths used to match a reply must be the ones sent on the successful attempt.
struct Batch {
    probe: Arc<Probe>,
    paths: Vec<PathBuf>,
    reply: Reply,
}

impl Connection {
    /// Scripts can call `nfile`, `ndir` and `nsize` using the probed attribute source.
    /// The timeout includes waiting for a session and excludes SSH login.
    pub async fn exec_file_script(
        &self,
        script: &str,
        args: &[OsString],
        cwd: &RemoteName,
        env: &[(OsString, OsString)],
        timeout: Duration,
    ) -> io::Result<Output> {
        let (_, out) = self
            .run_probed(
                |p| {
                    let body = format!("{}{script}", p.attributes.read_helpers());
                    let mut argv = ["/bin/sh", "-c", &body, "sh"].map(OsString::from).to_vec();
                    argv.extend_from_slice(args);
                    Ok((exec_line(&argv, Some(&cwd.host_path(&p.home)), env), None))
                },
                Some(BatchLimit::Time(timeout)),
                Retry::BeforeSentinel,
            )
            .await?;
        Ok(out.without_greeting())
    }

    async fn fetch(
        &self,
        query: Query<'_>,
        source: impl Fn(&Probe) -> io::Result<AttributeSource> + Sync,
    ) -> io::Result<Batch> {
        let mut paths = Vec::new();
        let (probe, out) = self
            .run_probed(
                |p| {
                    let line = query.line(source(p)?, &p.home);
                    let input = match query {
                        Query::Directory(_) => None,
                        Query::Paths { resolve, .. } => {
                            paths = resolve(&p.home);
                            Some(nul_ended(&paths))
                        }
                    };
                    Ok((line, input))
                },
                query
                    .follow()
                    .then_some(BatchLimit::Time(Duration::from_secs(45))),
                Retry::BeforeSentinel,
            )
            .await?;
        if !out.success() {
            return Err(ssh_error(&self.label(), &out));
        }
        let source = source(&probe)?;
        let reply = after_sentinel(&out.stdout)
            .and_then(|out| Reply::parse(out, source, self.salt))
            .ok_or_else(|| unexpected(&self.label()))?;
        Ok(Batch { probe, paths, reply })
    }

    async fn records(&self, query: Query<'_>) -> io::Result<Batch> {
        let mut batch = self.fetch(query, |p| Ok(p.attributes)).await?;
        if batch.probe.attributes != AttributeSource::Find {
            return Ok(batch);
        }
        // %D is the containing file system. Device rows need the major and minor numbers of st_rdev.
        let reply = &mut batch.reply;
        let paths: Vec<_> = reply
            .entries
            .iter()
            .filter(|e| e.stat.file_type().is_device())
            .map(|r| match query {
                Query::Directory(dir) => host_join(&dir.host_path(&batch.probe.home), &r.name),
                Query::Paths { .. } => r.name.clone(),
            })
            .collect();
        if paths.is_empty() {
            return Ok(batch);
        }
        let follow = query.follow();
        let details = self
            .fetch(
                Query::Paths {
                    resolve: &|_| paths.clone(),
                    follow,
                },
                |p| {
                    // These operands came from a completed listing. Never mix two sessions' records.
                    if p != batch.probe.as_ref() {
                        return Err(io::Error::new(io::ErrorKind::NotConnected, SESSION_CHANGED));
                    }
                    p.devices.ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::Unsupported,
                            format!(
                                "{}: find cannot report device numbers and neither stat nor ls is available",
                                self.label()
                            ),
                        )
                    })
                },
            )
            .await?;
        let devices = reply
            .entries
            .iter_mut()
            .filter(|e| e.stat.file_type().is_device());
        for (entry, detail) in devices.zip(details.reply.answers(&details.paths, follow)) {
            match detail {
                Ok(detail) if detail.stat.file_type().is_device() => entry.stat.special = detail.stat.special,
                Ok(detail) => {
                    // The path was replaced between the two reads.
                    entry.stat = detail.stat;
                    entry.link_target = detail.link_target;
                }
                Err(err) => {
                    reply
                        .errors
                        .insert(entry.name.clone().into_os_string(), err.to_string());
                }
            }
        }
        reply
            .entries
            .retain(|entry| !reply.errors.contains_key(entry.name.as_os_str()));
        Ok(batch)
    }

    async fn list_records(&self, dir: &RemoteName) -> io::Result<Vec<Record>> {
        let reply = self.records(Query::Directory(dir)).await?.reply;
        // Entries can vanish between listing the directory and reading their attributes.
        if let Some(err) = reply
            .errors
            .values()
            .map(|s| error_of_words(s))
            .find(|e| e.kind() != io::ErrorKind::NotFound)
        {
            return Err(err);
        }
        Ok(reply.entries)
    }

    /// Use the returned probe to interpret paths relative to the successful session's home.
    /// A connection failure affects the batch. Each missing or inaccessible path has its own error.
    pub async fn stat_paths(
        &self,
        resolve: impl Fn(&Path) -> Vec<PathBuf> + Sync,
    ) -> io::Result<(Arc<Probe>, Vec<io::Result<Stat>>)> {
        let batch = self
            .records(Query::Paths {
                resolve: &resolve,
                follow: true,
            })
            .await?;
        let stats = batch
            .reply
            .answers(&batch.paths, true)
            .into_iter()
            .map(|r| r.map(|r| r.stat))
            .collect();
        Ok((batch.probe, stats))
    }
}

/// Run listing, batch matching and save hashing on the services runtime to keep them off the core.
pub struct SshVfs {
    shared: Arc<Shared>,
}

struct Shared {
    config: Arc<SshConfig>,
    connections: Mutex<HashMap<ConnectionKey, Arc<Connection>>>,
    /// Wrappers on the same SSH route share a master until cleanup. Other
    /// instances and later connections must not retire a running job's socket.
    sockets: Mutex<HashMap<Vec<Hop>, Arc<str>>>,
}

impl std::fmt::Debug for SshVfs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshVfs")
            .field("config", &self.shared.config)
            .field("connections", &self.shared.connections.lock().len())
            .finish()
    }
}

/// The name stays unexpanded until the operation knows the session's home directory.
struct Target {
    conn: Arc<Connection>,
    name: RemoteName,
    retry: Retry,
}

impl Target {
    /// Opt in to replay only for queries that cannot change the file.
    fn for_read(mut self) -> Self {
        self.retry = Retry::BeforeSentinel;
        self
    }

    async fn run(
        &self,
        script: &str,
        line: impl Fn(&str, &Path) -> String + Sync,
        input: Option<Bytes>,
        limit: Option<usize>,
    ) -> io::Result<Bytes> {
        let out = self.run_to_end(script, line, input, limit).await?;
        self.answer(&out)
    }

    /// As [`Target::run`], returning the output of a failed run too.
    async fn run_to_end(
        &self,
        script: &str,
        line: impl Fn(&str, &Path) -> String + Sync,
        input: Option<Bytes>,
        limit: Option<usize>,
    ) -> io::Result<Output> {
        let (_, out) = self
            .conn
            .run_probed(
                |probe| {
                    let script = format!(
                        "{}{}{}{script}",
                        probe.tools.functions(),
                        probe.attributes.file_helpers(),
                        probe.id_helper()
                    );
                    Ok((line(&script, &probe.home), input.clone()))
                },
                limit.map(BatchLimit::Bytes),
                self.retry,
            )
            .await?;
        Ok(out)
    }

    fn answer(&self, out: &Output) -> io::Result<Bytes> {
        if !out.success() {
            return Err(ssh_error(&self.conn.label(), out));
        }
        if !out.stderr.is_empty() {
            log_unsynced(&self.conn.label(), &out.stderr);
        }
        let body = after_sentinel(&out.stdout).ok_or_else(|| unexpected(&self.conn.label()))?;
        Ok(out.stdout.slice(out.stdout.len() - body.len()..))
    }

    /// The revision in the host's own device numbers and time units, as `nfacts` reports it.
    fn revision(&self, mut revision: Revision) -> [String; 4] {
        if let Some(id) = &mut revision.id {
            id.dev ^= self.conn.salt;
        }
        revision.mtime = revision.mtime.map(attributes::time_steps);
        revision.words()
    }

    async fn save(
        &self,
        name: &Path,
        data: Bytes,
        prior_len: Option<usize>,
        request: &SaveRequest,
    ) -> io::Result<(Stat, How, Option<PathBuf>)> {
        let host = self.conn.label();
        let salt = self.conn.salt;
        let (expect, id, revision) = match request.expect {
            Expect::Absent => ("absent", None, [const { String::new() }; 4]),
            Expect::Any => ("any", None, [const { String::new() }; 4]),
            Expect::Present(revision) => ("present", revision.id, self.revision(revision)),
        };
        let mode = request
            .new_file_mode
            .map_or_else(|| "-".to_owned(), |mode| format!("{:o}", mode & 0o7777));
        let limit = format!("0{:o}", request.creation_limit().unwrap_or(0o666));
        let len = (data.len() - prior_len.unwrap_or(0)).to_string();
        let prior = prior_len.map(|n| n.to_string()).unwrap_or_default();
        let copy = save_copies::name(name, id);
        let flag = |on: bool| if on { "1" } else { "0" };
        let args = [
            flag(request.create_parents),
            &mode,
            &len,
            expect,
            &copy,
            flag(request.replace_protected),
        ]
        .into_iter()
        .chain(revision.iter().map(String::as_str))
        .chain([prior.as_str(), flag(request.no_follow), &limit])
        .map(OsStr::new)
        .collect::<Vec<_>>();
        let script = format!("{RESOLVE}{KEEP_ATTRIBUTES}{SAVE}");
        let line = |body: &str, home: &Path| {
            let path = self.name.host_path(home);
            let mut operands = vec![path.as_os_str()];
            operands.extend_from_slice(&args);
            login_line(body, &operands)
        };
        let out = self.run_to_end(&script, line, Some(data), None).await?;
        let printed = after_sentinel(&out.stdout).unwrap_or_default();
        // A file mount can refuse the rename after the host sent the stage's metadata.
        if out.status == ProcessExit::Code(SSH_FAILED)
            && let Some(copy) = printed
                .split(|&b| b == 0)
                .skip_while(|field| *field != b"copy")
                .nth(1)
        {
            // The host goes on with a write in place it has begun.
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                format!(
                    "the connection dropped; the save may have finished on {host}; the old text is at {}",
                    path_of_bytes(copy).display()
                ),
            ));
        }
        self.answer(&out).map_err(|err| {
            if err.kind() == io::ErrorKind::NotConnected {
                return io::Error::new(
                    err.kind(),
                    format!("The save may have finished. Check the file before retrying. {err}"),
                );
            }
            if err.to_string() == ChangedOnDisk.to_string() {
                return ChangedOnDisk.into();
            }
            err
        })?;
        let read = || {
            let (rest, real) = split_last_field(printed.strip_suffix(b"\0")?)?;
            let (rest, sure) = split_last_field(rest)?;
            let (rest, how) = split_last_field(rest)?;
            let last = printed[..=rest.len()].windows(3).rposition(|w| w == b"\0=\0");
            let stat = printed.get(last.map_or(2, |at| at + 3)..=rest.len())?;
            let mut stat = attributes::saved_stat(stat, salt)?;
            if sure != b"1" {
                // The metadata may belong to another writer.
                stat.id = None;
                stat.mtime = None;
            }
            Some((stat, how, real))
        };
        let (stat, how, real) = read().ok_or_else(|| unexpected(&host))?;
        let real = (!real.is_empty()).then(|| self.name.with_path(&path_of_bytes(real)).to_path());
        let how = match how {
            b"create" => How::Create,
            b"replace" => How::Replace,
            b"inplace" => How::InPlace,
            b"astray" | b"removed" => {
                return Err(io::Error::other(Astray::new(name, real, how == b"removed")));
            }
            _ => return Err(unexpected(&host)),
        };
        Ok((stat, how, real))
    }

    /// Path operands precede the script's literal arguments.
    async fn output(
        &self,
        script: &str,
        to: Option<&RemoteName>,
        args: &[&OsStr],
        input: Option<Bytes>,
        limit: Option<usize>,
    ) -> io::Result<Bytes> {
        self.run(
            script,
            |body, home| {
                let from = self.name.host_path(home);
                let to = to.map(|name| name.host_path(home));
                let mut operands = vec![from.as_os_str()];
                operands.extend(to.as_deref().map(Path::as_os_str));
                operands.extend_from_slice(args);
                login_line(body, &operands)
            },
            input,
            limit,
        )
        .await
    }

    async fn on_path(&self, script: &str) -> io::Result<Bytes> {
        self.output(script, None, &[], None, None).await
    }

    /// Check the approved entry on the host in the same call that changes it.
    async fn change_known(&self, known: &Stat, to: Option<&RemoteName>) -> io::Result<()> {
        if known.is_link() || !matches!(known.kind, FileKind::File | FileKind::Dir) {
            return Err(changed_meanwhile());
        }
        let [id, _, len, mut time] = if known.id.is_some() {
            self.revision(known.into())
        } else {
            // With only a time for proof, keep every digit from ls.
            Revision::from(known).words()
        };
        if let Some(to) = to {
            let kind = if known.kind == FileKind::Dir { "d" } else { "f" };
            if !known.tells_apart() {
                // POSIX ls prints a calendar date. There is no numeric time to compare.
                time = "-".to_owned();
            }
            let args = [RENAME_ONCE, kind, &id, &len, &time].map(OsStr::new);
            let script = format!(
                r#"{KNOWN}nknown "$1" "$4" "$5" "$6" "$7"; python3 -I -S -c "$3" "$1" "$2" "$4" "$5" "$6""#
            );
            self.output(&script, Some(to), &args, None, None).await.map(drop)
        } else {
            if known.kind != FileKind::File || !known.tells_apart() {
                return Err(changed_meanwhile());
            }
            let args = [id.as_str(), &len, &time].map(OsStr::new);
            let script = format!(
                r#"{DIRECT}{KNOWN}ndirect "${{1%/*}}" check; file="./${{1##*/}}"; nknown "$file" f "$2" "$3" "$4"; rm -- "$file""#
            );
            self.output(&script, None, &args, None, None).await.map(drop)
        }
    }
}

impl SshVfs {
    pub fn new(config: SshConfig) -> SshVfs {
        SshVfs {
            shared: Arc::new(Shared {
                config: Arc::new(config),
                connections: Mutex::new(HashMap::new()),
                sockets: Mutex::new(HashMap::new()),
            }),
        }
    }

    pub fn connection(&self, name: &RemoteName) -> Arc<Connection> {
        self.shared.connection(name)
    }

    pub fn create_private_dir(&self, path: PathBuf) -> BoxFuture<'static, io::Result<EntryId>> {
        self.spawn(move |fs| async move {
            let target = fs.target(&path)?;
            let id = target.on_path(r#"mkdir -m 700 -- "$1" && nid "$1""#).await?;
            EntryId::on_host(&String::from_utf8_lossy(&id), None)
                .filter(|id| id.kind() == FileKind::Dir)
                .ok_or_else(changed_meanwhile)
        })
    }

    /// Work through the checked working directory. Ignore only the fallback
    /// ctime, which changes when adding children, never a birth time.
    pub fn finish_directory(
        &self,
        path: PathBuf,
        entry: EntryId,
        stamp: String,
        mode: u32,
    ) -> BoxFuture<'static, io::Result<()>> {
        const FINISH: &str = concat!(
            r#"cd -P -- "$1" && now=$(nid .) && [ "${now%% c*}" = "${2%% c*}" ] || fail "it changed meanwhile"; "#,
            r#"[ -z "$3" ] || TZ=UTC0 touch -mct "$3" . || exit 1; chmod -- "$4" ."#,
        );
        self.spawn(move |fs| async move {
            let mode = format!("{mode:o}");
            let args = [
                OsStr::new(on_host(&entry)?),
                OsStr::new(&stamp),
                OsStr::new(&mode),
            ];
            fs.target(&path)?
                .output(FINISH, None, &args, None, None)
                .await
                .map(drop)
        })
    }

    /// The cached probe for an open connection. Describing a buffer never needs to contact its host.
    pub fn probe(&self, name: &RemoteName) -> Option<Arc<Probe>> {
        self.shared.connections.lock().get(&name.key())?.probe()
    }

    /// Read each name from the batch and hash stdin so newlines in names cannot split a reply.
    pub fn sha256_many(&self, names: Vec<RemoteName>) -> BoxFuture<'static, io::Result<Vec<String>>> {
        const SUMS: &str = concat!(
            "if command -v sha256sum >/dev/null; then sum() { sha256sum; }; ",
            "else sum() { shasum -a 256; }; fi; ",
            r#"for p do [ -f "$p" ] && sum < "$p" || exit 1; done"#,
        );
        self.spawn(move |fs| async move {
            let Some(first) = names.first() else {
                return Ok(Vec::new());
            };
            if names.iter().any(|name| name.hops() != first.hops()) {
                return Err(across_hosts());
            }
            let conn = fs.connection(first);
            let (_, out) = conn
                .run_probed(
                    |probe| {
                        let paths: Vec<_> = names.iter().map(|n| n.host_path(&probe.home)).collect();
                        let line = login_line(attributes::BATCH, &[OsStr::new(SUMS)]);
                        Ok((line, Some(nul_ended(&paths))))
                    },
                    Some(BatchLimit::Bytes((64 << 10) + 80 * names.len())),
                    Retry::BeforeSentinel,
                )
                .await?;
            if !out.success() {
                return Err(ssh_error(&conn.label(), &out));
            }
            let sums = after_sentinel(&out.stdout)
                .and_then(|body| std::str::from_utf8(body).ok())
                .and_then(|text| {
                    text.lines()
                        .map(|line| {
                            let sum = line.split_ascii_whitespace().next()?;
                            (sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_hexdigit()))
                                .then(|| sum.to_ascii_lowercase())
                        })
                        .collect::<Option<Vec<_>>>()
                });
            sums.filter(|sums| sums.len() == names.len())
                .ok_or_else(|| unexpected(&conn.label()))
        })
    }

    fn write_staged(
        &self,
        p: &Path,
        data: Bytes,
        mode: Option<u32>,
        how: &'static str,
    ) -> BoxFuture<'_, io::Result<()>> {
        let path = p.to_owned();
        self.spawn(move |fs| async move {
            let target = fs.target(&path)?;
            let len = data.len().to_string();
            let mode = mode.map_or_else(|| "-".to_owned(), |m| format!("{:o}", m & 0o777));
            target
                .output(
                    WRITE_STAGED,
                    None,
                    &[OsStr::new(&len), OsStr::new(&mode), OsStr::new(how)],
                    Some(data),
                    None,
                )
                .await
                .map(drop)
        })
    }

    pub fn connections(&self) -> Vec<Arc<Connection>> {
        self.shared.connections.lock().values().cloned().collect()
    }

    /// Uses only the cached home of an open connection.
    pub fn absolute(&self, path: &Path) -> Option<PathBuf> {
        let name = RemoteName::parse(path)?;
        let probe = self.probe(&name)?;
        Some(name.with_path(&name.host_path(&probe.home)).to_path())
    }

    /// Returns `false` if the connection was already forgotten.
    pub async fn forget(&self, key: &ConnectionKey) -> io::Result<bool> {
        let conn = {
            let mut connections = self.shared.connections.lock();
            let Some(conn) = connections.remove(key) else {
                return Ok(false);
            };
            let mut sockets = self.shared.sockets.lock();
            let hops = key.ssh_hops();
            if sockets.get(hops).is_some_and(|s| Arc::ptr_eq(s, &conn.socket)) {
                sockets.remove(hops);
            }
            conn
        };
        conn.forgotten.send_replace(true);
        let _turn = conn.opening.lock().await;
        conn.drain().await;
        // Give optional reads a chance to release their probes before counting owners.
        let _ = tokio::time::timeout(Duration::from_millis(100), conn.forgotten.closed()).await;
        // A running job holds its probe through HostInfo. Keep its original
        // signal route until the last session ends and ControlPersist expires.
        let in_use = {
            let mut probe = conn.probe.lock();
            drop(probe.take_if(|p| Arc::strong_count(p) == 1));
            probe.is_some()
        };
        if in_use || Arc::strong_count(&conn.socket) > 1 {
            conn.tell(ConnectionEventKind::Closed);
        } else {
            conn.stop_master().await?;
        }
        Ok(true)
    }

    fn spawn<T, Fut>(&self, work: impl FnOnce(Arc<Shared>) -> Fut) -> BoxFuture<'static, io::Result<T>>
    where
        T: Send + 'static,
        Fut: Future<Output = io::Result<T>> + Send + 'static,
    {
        let task = work(Arc::clone(&self.shared));
        let rt = self.shared.config.rt.clone();
        // The read's policy must cross to the services runtime with it.
        let background = BACKGROUND_READ.try_with(Clone::clone).ok();
        Box::pin(async move {
            if polling() {
                spawn_on(&rt, poll_files(task)).await
            } else if let Some(cancel) = background {
                spawn_on(&rt, BACKGROUND_READ.scope(cancel, task)).await
            } else {
                spawn_on(&rt, task).await
            }
        })
    }
}

impl Shared {
    fn connection(&self, name: &RemoteName) -> Arc<Connection> {
        let key = name.key();
        let mut connections = self.connections.lock();
        let conn = connections.entry(key.clone()).or_insert_with(|| {
            use std::hash::{BuildHasher as _, RandomState};
            let mut sockets = self.sockets.lock();
            let socket = sockets.entry(key.ssh_hops().to_vec()).or_insert_with(|| {
                let salt = RandomState::new().hash_one(std::process::id());
                let route = xxhash_rust::xxh3::xxh3_128_with_seed(prefix_of(key.ssh_hops()).as_bytes(), salt);
                Arc::from(format!("{route:032x}"))
            });
            Arc::new(Connection::new(key, Arc::clone(&self.config), Arc::clone(socket)))
        });
        Arc::clone(conn)
    }

    fn target(&self, path: &Path) -> io::Result<Target> {
        let name = RemoteName::operand(path)?;
        let conn = self.connection(&name);
        Ok(Target {
            conn,
            name,
            retry: Retry::OnlyIfRefused,
        })
    }

    fn pair(&self, from: &Path, to: &Path) -> io::Result<(Target, RemoteName)> {
        let target = self.target(from)?;
        if RemoteName::parse(to).is_none_or(|name| name.key() != target.name.key()) {
            return Err(across_hosts());
        }
        Ok((target, RemoteName::operand(to)?))
    }

    /// The flag indicates whether more bytes were available.
    async fn read_upto(&self, path: &Path, limit: Option<u64>) -> io::Result<(Bytes, bool)> {
        let target = self.target(path)?.for_read();
        let Some(limit) = limit else {
            return Ok((target.on_path(READ).await?, false));
        };
        let count = limit.saturating_add(1).to_string();
        let args = [OsStr::new(&count)];
        // The login shell's greeting may come first: room for it on top of the bytes asked.
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        let keep = limit.saturating_add(64 << 10);
        let bytes = target.output(READ_HEAD, None, &args, None, Some(keep)).await?;
        Ok(limit_head(bytes, limit))
    }

    /// Keep per-path errors so callers can decide whether to treat unreachable entries as missing.
    async fn records(&self, paths: &[PathBuf], follow: bool) -> Vec<io::Result<Record>> {
        let mut groups: HashMap<ConnectionKey, Vec<(usize, RemoteName)>> = HashMap::new();
        let mut found = Vec::with_capacity(paths.len());
        for (i, path) in paths.iter().enumerate() {
            found.push(Err(io::ErrorKind::InvalidInput.into()));
            match RemoteName::operand(path) {
                Ok(name) => groups.entry(name.key()).or_default().push((i, name)),
                Err(err) => found[i] = Err(err),
            }
        }
        let runs = groups.into_values().map(|names| self.host_records(names, follow));
        for answers in futures_util::future::join_all(runs).await {
            for (i, record) in answers {
                found[i] = record;
            }
        }
        found
    }

    async fn host_entry_ids(&self, names: &[RemoteName]) -> io::Result<Vec<io::Result<EntryId>>> {
        let Some(first) = names.first() else {
            return Ok(Vec::new());
        };
        let conn = self.connection(first);
        let (_, out) = conn
            .run_probed(
                |probe| {
                    let paths: Vec<_> = names.iter().map(|name| name.host_path(&probe.home)).collect();
                    let line = login_line(attributes::BATCH, &[OsStr::new(&probe.id_worker())]);
                    Ok((line, Some(nul_ended(&paths))))
                },
                None,
                Retry::BeforeSentinel,
            )
            .await?;
        if !out.success() {
            return Err(ssh_error(&conn.label(), &out));
        }
        after_sentinel(&out.stdout)
            .and_then(|out| attributes::entry_ids(out, names.len(), conn.salt))
            .ok_or_else(|| unexpected(&conn.label()))
    }

    async fn host_records(
        &self,
        names: Vec<(usize, RemoteName)>,
        follow: bool,
    ) -> Vec<(usize, io::Result<Record>)> {
        let Some((_, first)) = names.first() else {
            return Vec::new();
        };
        let conn = self.connection(first);
        let resolve = |home: &Path| names.iter().map(|(_, name)| name.host_path(home)).collect();
        let batch = match conn
            .records(Query::Paths {
                resolve: &resolve,
                follow,
            })
            .await
        {
            Ok(batch) => batch,
            Err(err) => {
                return names
                    .into_iter()
                    .map(|(i, _)| (i, Err(io::Error::new(err.kind(), err.to_string()))))
                    .collect();
            }
        };
        let records = batch.reply.answers(&batch.paths, follow);
        names.into_iter().zip(records).map(|((i, _), r)| (i, r)).collect()
    }
}

fn on_host(entry: &EntryId) -> io::Result<&str> {
    entry
        .host_text()
        .ok_or_else(|| io::Error::other(super::vfs::REPLACED))
}

fn nul_ended(paths: &[PathBuf]) -> Bytes {
    let mut out = Vec::with_capacity(paths.iter().map(|p| p.as_os_str().len() + 1).sum());
    for path in paths {
        out.extend_from_slice(path.as_os_str().as_encoded_bytes());
        out.push(0);
    }
    Bytes::from(out)
}

impl Vfs for SshVfs {
    fn read(&self, p: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
        let path = p.to_path_buf();
        self.spawn(move |fs| async move { fs.read_upto(&path, None).await.map(|(bytes, _)| bytes) })
    }

    fn read_max(&self, p: &Path, limit: u64) -> BoxFuture<'_, io::Result<Bytes>> {
        let path = p.to_path_buf();
        self.spawn(move |fs| async move {
            match fs.read_upto(&path, Some(limit)).await? {
                (_, true) => Err(too_large(limit)),
                (bytes, false) => Ok(bytes),
            }
        })
    }

    fn read_head(&self, p: &Path, limit: u64) -> BoxFuture<'_, io::Result<(Bytes, bool)>> {
        let path = p.to_path_buf();
        self.spawn(move |fs| async move { fs.read_upto(&path, Some(limit)).await })
    }

    fn read_at(&self, p: &Path, offset: u64, len: u64) -> BoxFuture<'_, io::Result<Bytes>> {
        let path = p.to_path_buf();
        self.spawn(move |fs| async move {
            let target = fs.target(&path)?.for_read();
            let block = len.clamp(1, 64 << 10);
            let prefix = offset % block;
            let count = (u128::from(prefix) + u128::from(len)).div_ceil(u128::from(block));
            let (block, skip, count) = (block.to_string(), (offset / block).to_string(), count.to_string());
            let args = [OsStr::new(&block), OsStr::new(&skip), OsStr::new(&count)];
            let bytes = target.output(READ_AT, None, &args, None, None).await?;
            let start = bytes.len().min(prefix as usize);
            let length = usize::try_from(len)
                .unwrap_or(usize::MAX)
                .min(bytes.len() - start);
            Ok(bytes.slice(start..start + length))
        })
    }

    fn stat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
        let path = p.to_path_buf();
        self.spawn(move |fs| async move {
            let target = fs.target(&path)?;
            target.conn.stat(target.name).await
        })
    }

    fn lstat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
        let path = p.to_owned();
        self.spawn(move |fs| async move {
            let target = fs.target(&path)?;
            let batch = target
                .conn
                .records(Query::Paths {
                    resolve: &|home| vec![target.name.host_path(home)],
                    follow: false,
                })
                .await?;
            batch
                .reply
                .answers(&batch.paths, false)
                .pop()
                .ok_or_else(|| unexpected(&target.conn.label()))?
                .map(|record| record.stat)
        })
    }

    /// A missing result can also mean the host was unreachable.
    fn stat_many(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, Vec<Option<Stat>>> {
        let count = paths.len();
        let found = self.spawn(move |fs| async move {
            // A link that stays a link through `-L` leads nowhere.
            Ok(fs
                .records(&paths, true)
                .await
                .into_iter()
                .map(|found| found.ok().map(|r| r.stat).filter(|s| s.kind != FileKind::Symlink))
                .collect::<Vec<_>>())
        });
        Box::pin(async move { found.await.unwrap_or_else(|_| vec![None; count]) })
    }

    fn lstat_many_checked(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, io::Result<Vec<io::Result<Stat>>>> {
        self.spawn(move |fs| async move {
            Ok(fs
                .records(&paths, false)
                .await
                .into_iter()
                .map(|result| result.map(|r| r.stat))
                .collect())
        })
    }

    fn entry_ids(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, io::Result<Vec<io::Result<EntryId>>>> {
        self.spawn(move |fs| async move {
            let mut ids = Vec::with_capacity(paths.len());
            let mut hosts: HashMap<ConnectionKey, (Vec<usize>, Vec<RemoteName>)> = HashMap::new();
            for (i, path) in paths.iter().enumerate() {
                ids.push(Err(io::ErrorKind::NotFound.into()));
                match RemoteName::operand(path) {
                    Ok(name) => {
                        let (at, names) = hosts.entry(name.key()).or_default();
                        at.push(i);
                        names.push(name);
                    }
                    Err(err) => ids[i] = Err(err),
                }
            }
            for (at, names) in hosts.into_values() {
                for (i, id) in at.into_iter().zip(fs.host_entry_ids(&names).await?) {
                    ids[i] = id;
                }
            }
            Ok(ids)
        })
    }

    /// A missing result can also mean the host was unreachable.
    fn lstat_many(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, Vec<Option<DirEntry>>> {
        let count = paths.len();
        let found = self.spawn(move |fs| async move {
            let found = fs.records(&paths, false).await;
            Ok(paths
                .iter()
                .zip(found)
                .map(|(path, found)| {
                    let record = found.ok()?;
                    Some(DirEntry {
                        name: path.file_name().map(OsStr::to_owned).unwrap_or_default(),
                        stat: record.stat,
                        link_target: record.link_target,
                    })
                })
                .collect::<Vec<_>>())
        });
        Box::pin(async move { found.await.unwrap_or_else(|_| vec![None; count]) })
    }

    fn writable(&self, p: &Path) -> BoxFuture<'_, io::Result<bool>> {
        let path = p.to_path_buf();
        self.spawn(move |fs| async move {
            let out = fs.target(&path)?.for_read().on_path(WRITABLE).await?;
            Ok(out.as_ref() == b"y")
        })
    }

    fn canonicalize(&self, p: &Path) -> BoxFuture<'_, io::Result<PathBuf>> {
        let path = p.to_path_buf();
        self.spawn(move |fs| async move {
            let target = fs.target(&path)?.for_read();
            let out = target.on_path(CANONICALIZE).await?;
            let real = out.strip_suffix(b"\n").unwrap_or(&out);
            Ok(target.name.with_path(&host_path_of_bytes(real)).to_path())
        })
    }

    fn free_space(&self, dir: &Path) -> BoxFuture<'_, io::Result<u64>> {
        let path = dir.to_path_buf();
        self.spawn(move |fs| async move {
            let target = fs.target(&path)?.for_read();
            let out = target.on_path(FREE_SPACE).await?;
            let kib: u64 = String::from_utf8_lossy(&out)
                .split_ascii_whitespace()
                .nth(3)
                .and_then(|field| field.parse().ok())
                .ok_or_else(|| unexpected(&target.conn.label()))?;
            Ok(kib.saturating_mul(1024))
        })
    }

    fn owner_names(&self, dir: &Path, uids: Vec<u32>, gids: Vec<u32>) -> BoxFuture<'_, Option<OwnerNames>> {
        let path = dir.to_path_buf();
        let named = self.spawn(move |fs| async move {
            let name = RemoteName::parse(&path).ok_or_else(|| io::Error::other("not a remote name"))?;
            let conn = fs.connection(&name);
            let count = uids.len().to_string();
            let ids: Vec<String> = uids.iter().chain(&gids).map(u32::to_string).collect();
            let mut args: Vec<&OsStr> = vec![OsStr::new(&count)];
            args.extend(ids.iter().map(OsStr::new));
            let out = conn.run(OWNER_NAMES, &args, None, None).await?;
            let body = after_sentinel(&out.stdout).ok_or_else(|| unexpected(&conn.label()))?;
            let mut names = body
                .split(|&b| b == 0)
                .map(|n| (!n.is_empty()).then(|| String::from_utf8_lossy(n).into_owned()));
            let users = uids.into_iter().map(|id| (id, names.next().flatten())).collect();
            let groups = gids.into_iter().map(|id| (id, names.next().flatten())).collect();
            Ok(OwnerNames { users, groups })
        });
        Box::pin(async move { Some(named.await.unwrap_or_default()) })
    }

    fn list_dir(&self, p: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
        let path = p.to_path_buf();
        self.spawn(move |fs| async move {
            let target = fs.target(&path)?;
            let records = target.conn.list_records(&target.name).await?;
            let mut entries: Vec<DirEntry> = records
                .into_iter()
                .map(|record| DirEntry {
                    name: record.name.into_os_string(),
                    stat: record.stat,
                    link_target: record.link_target,
                })
                .collect();
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(entries)
        })
    }

    /// Send the verified old bytes back for comparison after transfer. Hash only the new bytes.
    fn save(&self, p: &Path, data: Bytes, request: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
        /// An unconditional save may retry if another writer takes the name.
        const ANY_TRIES: u32 = 3;
        let (path, request) = (p.to_path_buf(), request.clone());
        self.spawn(move |fs| async move {
            let target = fs.target(&path)?;
            let prior = if request.expected_hash.is_some() {
                let (old, more) = fs.read_upto(&path, Some(u64::from(u32::MAX))).await?;
                if more {
                    return Err(ChangedOnDisk.into());
                }
                Some(old)
            } else {
                None
            };
            let guard = request.clone();
            let (data, prior_len, hash) =
                tokio::task::spawn_blocking(move || guard.helper_input(data, prior))
                    .await
                    .map_err(|err| io::Error::other(format!("the save's hash stopped: {err}")))?
                    .ok_or(ChangedOnDisk)?;
            let mut tries = 1;
            let (stat, how, referent) = loop {
                match target.save(&path, data.clone(), prior_len, &request).await {
                    Err(err)
                        if request.expect == Expect::Any
                            && prior_len.is_none()
                            && super::not_as_expected(&err)
                            && tries < ANY_TRIES =>
                    {
                        tries += 1;
                    }
                    result => break result?,
                }
            };
            Ok(SavedFile {
                stat,
                hash,
                how,
                referent,
            })
        })
    }

    fn move_new(&self, from: &Path, to: &Path) -> BoxFuture<'_, io::Result<()>> {
        let (from, to) = (from.to_path_buf(), to.to_path_buf());
        self.spawn(move |fs| async move {
            let (target, to) = fs.pair(&from, &to)?;
            target
                .output(r#"nmove_new "$1" "$2""#, Some(&to), &[], None, None)
                .await
                .map(drop)
        })
    }

    fn publish_staged(&self, from: &Path, to: &Path) -> BoxFuture<'_, io::Result<()>> {
        let (from, to) = (from.to_owned(), to.to_owned());
        self.spawn(move |fs| async move {
            let (target, to) = fs.pair(&from, &to)?;
            target
                .output(PUBLISH_STAGED, Some(&to), &[], None, None)
                .await
                .map(drop)
        })
    }

    fn remove_stage(&self, dir: &Path) -> BoxFuture<'_, io::Result<()>> {
        let dir = dir.to_owned();
        self.spawn(move |fs| async move { fs.target(&dir)?.on_path(REMOVE_STAGE).await.map(drop) })
    }

    fn rename_known(&self, from: &Path, to: &Path, known: &Stat) -> BoxFuture<'_, io::Result<()>> {
        let (from, to, known) = (from.to_path_buf(), to.to_path_buf(), known.clone());
        self.spawn(move |fs| async move {
            let (target, to) = fs.pair(&from, &to)?;
            target.change_known(&known, Some(&to)).await
        })
    }

    fn can_rename_known(&self, path: &Path) -> BoxFuture<'_, io::Result<()>> {
        let path = path.to_path_buf();
        self.spawn(move |fs| async move {
            let args = [OsStr::new(RENAME_ONCE)];
            fs.target(&path)?
                .for_read()
                .output(CAN_RENAME, None, &args, None, None)
                .await
                .map(drop)
        })
    }

    fn create_direct(&self, path: &Path, kind: FileKind) -> BoxFuture<'_, io::Result<()>> {
        let path = path.to_path_buf();
        self.spawn(move |fs| async move {
            let script = match kind {
                FileKind::Dir => format!(r#"{DIRECT}ndirect "$1" make"#),
                FileKind::File => {
                    format!(r#"{DIRECT}ndirect "${{1%/*}}" make; set -- "./${{1##*/}}"; {CREATE_FILE}"#)
                }
                _ => return Err(io::ErrorKind::InvalidInput.into()),
            };
            fs.target(&path)?.on_path(&script).await.map(drop)
        })
    }

    fn write_exclusive(&self, p: &Path, data: Bytes, mode: Option<u32>) -> BoxFuture<'_, io::Result<()>> {
        self.write_staged(p, data, mode, "new")
    }

    fn sync_parent(&self, p: &Path) -> BoxFuture<'_, io::Result<()>> {
        let path = p.to_owned();
        self.spawn(move |fs| async move { fs.target(&path)?.on_path(r#"nsync_parent "$1""#).await.map(drop) })
    }

    fn write_new(&self, p: &Path, data: Bytes, mode: u32) -> BoxFuture<'_, io::Result<()>> {
        self.write_staged(p, data, Some(mode & !crate::umask()), "replace")
    }

    fn rename(&self, from: &Path, to: &Path) -> BoxFuture<'_, io::Result<()>> {
        let (from, to) = (from.to_path_buf(), to.to_path_buf());
        self.spawn(move |fs| async move {
            let (target, to) = fs.pair(&from, &to)?;
            target.output(RENAME, Some(&to), &[], None, None).await.map(drop)
        })
    }

    fn copy(&self, from: &Path, to: &Path, o: CopyOpts) -> BoxFuture<'_, io::Result<u64>> {
        let (from, to) = (from.to_path_buf(), to.to_path_buf());
        self.spawn(move |fs| async move {
            let (target, to) = fs.pair(&from, &to)?;
            let mut flags = String::new();
            if o.recursive {
                flags.push('R');
            }
            if o.preserve {
                flags.push('p');
            }
            let flag = |on: bool| OsStr::new(if on { "1" } else { "0" });
            let args = [OsStr::new(&flags), flag(o.overwrite), flag(o.recursive)];
            let out = target.output(COPY, Some(&to), &args, None, None).await?;
            let invalid = || unexpected(&target.conn.label());
            let sizes = std::str::from_utf8(&out).map_err(|_| invalid())?.trim_end();
            sizes
                .split('\n')
                .try_fold(0u64, |total, size| total.checked_add(size.parse().ok()?))
                .ok_or_else(invalid)
        })
    }

    fn remove(&self, p: &Path, o: RemoveOpts) -> BoxFuture<'_, io::Result<()>> {
        let path = p.to_path_buf();
        self.spawn(move |fs| async move {
            let target = fs.target(&path)?;
            let recursive = OsStr::new(if o.recursive { "1" } else { "0" });
            let args = [recursive];
            target.output(REMOVE, None, &args, None, None).await.map(drop)
        })
    }

    fn remove_entry(&self, p: &Path, entry: &EntryId, cancel: CancelToken) -> BoxFuture<'_, io::Result<()>> {
        let (path, entry) = (p.to_path_buf(), entry.clone());
        self.spawn(move |fs| async move {
            super::ops::check_cancel(&cancel)?;
            let target = fs.target(&path)?;
            let args = [OsStr::new(on_host(&entry)?)];
            target
                .output(REMOVE_ENTRY, None, &args, None, None)
                .await
                .map(drop)
        })
    }

    fn create_file(&self, p: &Path) -> BoxFuture<'_, io::Result<()>> {
        let path = p.to_path_buf();
        self.spawn(move |fs| async move { fs.target(&path)?.on_path(CREATE_FILE).await.map(drop) })
    }

    fn remove_file(&self, p: &Path) -> BoxFuture<'_, io::Result<()>> {
        let path = p.to_path_buf();
        self.spawn(move |fs| async move {
            fs.target(&path)?
                .on_path(r#"([ -f "$1" ] || [ -L "$1" ]) && rm -- "$1""#)
                .await
                .map(drop)
        })
    }

    fn remove_known(&self, p: &Path, known: &Stat) -> BoxFuture<'_, io::Result<()>> {
        let (path, known) = (p.to_path_buf(), known.clone());
        self.spawn(move |fs| async move { fs.target(&path)?.change_known(&known, None).await })
    }

    fn remove_empty_dir(&self, p: &Path) -> BoxFuture<'_, io::Result<()>> {
        let path = p.to_path_buf();
        self.spawn(move |fs| async move { fs.target(&path)?.on_path(r#"rmdir -- "$1""#).await.map(drop) })
    }

    fn create_dir_all(&self, p: &Path) -> BoxFuture<'_, io::Result<()>> {
        let path = p.to_path_buf();
        self.spawn(move |fs| async move { fs.target(&path)?.on_path(CREATE_DIR_ALL).await.map(drop) })
    }

    fn set_permissions(&self, p: &Path, mode: u32) -> BoxFuture<'_, io::Result<()>> {
        let path = p.to_path_buf();
        self.spawn(move |fs| async move {
            let target = fs.target(&path)?;
            let mode = format!("{:o}", mode & 0o7777);
            let args = [OsStr::new(&mode)];
            target
                .output(SET_PERMISSIONS, None, &args, None, None)
                .await
                .map(drop)
        })
    }

    fn symlink(&self, target: &Path, link: &Path) -> BoxFuture<'_, io::Result<()>> {
        let (points, link) = (target.to_path_buf(), link.to_path_buf());
        self.spawn(move |fs| async move {
            let at = fs.target(&link)?;
            let remote = is_remote(&points)
                .then(|| RemoteName::operand(&points))
                .transpose()?;
            if remote.as_ref().is_some_and(|name| name.key() != at.name.key()) {
                return Err(across_hosts());
            }
            at.run(
                SYMLINK,
                |body, home| {
                    let resolved = remote.as_ref().map(|name| name.host_path(home));
                    let points = resolved.as_deref().unwrap_or(&points);
                    login_line(body, &[points.as_os_str(), at.name.host_path(home).as_os_str()])
                },
                None,
                None,
            )
            .await
            .map(drop)
        })
    }

    fn hard_link(&self, target: &Path, link: &Path) -> BoxFuture<'_, io::Result<()>> {
        let (target, link) = (target.to_path_buf(), link.to_path_buf());
        self.spawn(move |fs| async move {
            let (at, link) = fs.pair(&target, &link)?;
            at.output(HARD_LINK, Some(&link), &[], None, None).await.map(drop)
        })
    }

    fn trash_entry(&self, p: &Path, entry: &EntryId) -> BoxFuture<'_, io::Result<()>> {
        let (path, entry) = (p.to_path_buf(), entry.clone());
        self.spawn(move |fs| async move {
            let target = fs.target(&path)?;
            let entry = OsStr::new(on_host(&entry)?);
            target
                .run(
                    TRASH,
                    |body, home| {
                        let host = target.name.host_path(home);
                        let encoded = crate::file_uri::from_path(&host)
                            .and_then(|uri| uri.strip_prefix("file://").map(str::to_owned))
                            .unwrap_or_else(|| host.to_string_lossy().into_owned());
                        let name = host.file_name().map(crate::trash::trash_name).unwrap_or_default();
                        login_line(body, &[host.as_os_str(), entry, OsStr::new(&encoded), &name])
                    },
                    None,
                    None,
                )
                .await
                .map(drop)
        })
    }
}

mod chunks;

/// Small files need only one read and one upload.
const TRANSFER_CHUNK: u64 = 8 << 20;

pub fn across_hosts() -> io::Error {
    io::Error::new(
        io::ErrorKind::CrossesDevices,
        "both names must be on the same host",
    )
}

fn check_across(stat: &Stat) -> io::Result<()> {
    if stat.kind == FileKind::Dir {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "ned cannot copy or move a folder between hosts. Pack it into an archive first.",
        ));
    }
    Ok(())
}

enum Moved {
    Bytes(Bytes),
    Hash(u128),
}

async fn finish_local_move(source: &dyn Vfs, from: PathBuf, original: Stat, moved: Moved) -> io::Result<()> {
    let claim = super::atomic::temp_path(&super::atomic::parent_of(&from)?, Path::new("move"))?;
    source.move_new(&from, &claim).await?;
    let result = async {
        let claimed = move_stat(source, &claim).await?;
        if !claimed_unchanged(&original, &claimed, &claim) {
            return Err(io::Error::other("source changed during move"));
        }
        let path = claim.clone();
        tokio::task::spawn_blocking(move || {
            super::ops::remove_verified(&path, &claimed, |file| match moved {
                Moved::Bytes(bytes) => super::ops::same_contents(file, bytes.as_ref()),
                Moved::Hash(hash) => Ok(super::ops::content_hash(file)? == hash),
            })
        })
        .await
        .map_err(io::Error::other)?
    }
    .await;
    if let Err(err) = result {
        return Err(restore_move(source, &claim, &from, err).await);
    }
    Ok(())
}

async fn unstaged(fs: &dyn Vfs, staged: &Path, err: io::Error) -> io::Error {
    match super::if_present(fs.remove_file(staged).await) {
        Ok(_) => err,
        Err(left) => super::ops::left_behind(&err, staged, &left),
    }
}

fn incoming_mode(approved: Option<&Approved>, source_mode: u32) -> u32 {
    approved
        .filter(|old| old.stat.kind == FileKind::File)
        .map_or(source_mode, |old| old.stat.mode)
}

async fn publish_local_move(
    fs: &dyn Vfs,
    to: &Path,
    approved: Option<Approved>,
    mode: u32,
    bytes: Bytes,
    cancel: &CancelToken,
) -> io::Result<()> {
    super::ops::check_cancel(cancel)?;
    let parent = super::atomic::parent_of(to)?;
    let staged = super::atomic::temp_path(&parent, Path::new("incoming"))?;
    let mode = incoming_mode(approved.as_ref(), mode);
    fs.stage_file(&staged, bytes, mode).await?;
    publish_staged(fs, to, approved.as_ref(), staged, cancel, chunks::Action::Move).await
}

async fn publish_staged(
    fs: &dyn Vfs,
    to: &Path,
    approved: Option<&Approved>,
    staged: PathBuf,
    cancel: &CancelToken,
    action: chunks::Action,
) -> io::Result<()> {
    let result = async {
        super::ops::check_cancel(cancel)?;
        match approved {
            Some(old) => old.replace(fs, &staged, to).await,
            None if action == (chunks::Action::Copy { overwrite: true }) => fs.rename(&staged, to).await,
            None => fs.move_new(&staged, to).await,
        }
    }
    .await;
    if let Err(err) = result {
        return Err(unstaged(fs, &staged, err).await);
    }
    let synced = fs.sync_parent(to).await;
    if action == chunks::Action::Move {
        synced
    } else {
        super::atomic::after_save(to, synced);
        Ok(())
    }
}

/// Replace a link itself and preserve the mode of a regular file.
async fn replace_local(
    fs: &dyn Vfs,
    to: &Path,
    mode: u32,
    bytes: Bytes,
    cancel: &CancelToken,
) -> io::Result<()> {
    let mode = super::if_present(fs.lstat(to).await)?
        .filter(|old| old.kind == FileKind::File)
        .map_or(mode, |old| old.mode);
    let staged = super::atomic::temp_path(&super::atomic::parent_of(to)?, Path::new("copy"))?;
    fs.stage_file(&staged, bytes, mode).await?;
    publish_staged(
        fs,
        to,
        None,
        staged,
        cancel,
        chunks::Action::Copy { overwrite: true },
    )
    .await
}

/// The initial non-following lookup binds the absolute name, attributes and
/// transport. No later step may retry on a new login, even with the same home.
#[derive(Clone)]
struct RemoteMove {
    conn: Arc<Connection>,
    probe: Arc<Probe>,
    name: RemoteName,
    path: PathBuf,
    stamp: String,
}

/// A dropped transfer can look like EOF. Keep the upload only if all `$3` bytes arrived.
const UPLOAD: &str = concat!(
    r#"d=${1%/*}/$2; mkdir -m 700 -- "$d" || exit 1; "#,
    r#"nclean() { rm -f -- "$d/new"; rmdir -- "$d"; }; trap nclean EXIT; "#,
    r#"cat > "$d/new" && size=$(nsize "$d/new") && [ "$size" = "$3" ] || exit 1; trap - EXIT"#,
);

/// Remove only `new`. A failed restore may have left the original in this directory.
const DISCARD: &str = r#"d=${1%/*}/$2; [ -d "$d" ] || exit 0; rm -f -- "$d/new"; rmdir -- "$d""#;

const DISCARD_WAIT: Duration = Duration::from_secs(3);

impl RemoteMove {
    async fn inspect(target: Target) -> io::Result<(Self, Option<Stat>)> {
        let conn = target.conn;
        let (probe, out) = conn.run_probed(|probe| {
            if probe.session.is_none() {
                return Err(io::Error::new(io::ErrorKind::Unsupported, "no session identity for a move between hosts"));
            }
            let script = format!(
                r#"{}{}file=$1; if npresent "$file"; then row=$({}) || exit 1; printf "%s" "$row"; fi"#,
                LOOKUP, probe.attributes.file_helpers(), probe.attributes.move_stamp()?
            );
            let path = target.name.host_path(&probe.home);
            Ok((login_line(&script, &[path.as_os_str()]), None))
        }, None, Retry::BeforeSentinel).await?;
        if !out.success() {
            return Err(ssh_error(&conn.label(), &out));
        }
        let invalid = || unexpected(&conn.label());
        let body = after_sentinel(&out.stdout).ok_or_else(invalid)?;
        let stamp = std::str::from_utf8(body).map_err(|_| invalid())?.to_owned();
        let stat = if stamp.is_empty() {
            None
        } else {
            let stat = probe
                .attributes
                .parse_text(&stamp, conn.salt)
                .ok_or_else(invalid)?;
            stat.id.ok_or(io::ErrorKind::Unsupported)?;
            Some(stat)
        };
        let path = target.name.host_path(&probe.home);
        Ok((
            Self {
                conn,
                probe,
                name: target.name,
                path,
                stamp,
            },
            stat,
        ))
    }

    async fn run(
        &self,
        script: &str,
        args: &[&str],
        input: Option<Bytes>,
        limit: Option<usize>,
    ) -> io::Result<Bytes> {
        let words = args.iter().map(OsStr::new).collect::<Vec<_>>();
        self.run_words(script, &words, input, limit).await
    }

    async fn run_words(
        &self,
        script: &str,
        args: &[&OsStr],
        input: Option<Bytes>,
        limit: Option<usize>,
    ) -> io::Result<Bytes> {
        let conn = &self.conn;
        let current = || conn.probe().is_some_and(|p| Arc::ptr_eq(&p, &self.probe));
        if !current() {
            return Err(io::Error::new(io::ErrorKind::NotConnected, SESSION_CHANGED));
        }
        let script = format!(
            "{}{}{script}",
            self.probe.tools.functions(),
            self.probe.attributes.file_helpers()
        );
        let mut words = vec![self.path.as_os_str()];
        words.extend_from_slice(args);
        let line = login_line(&script, &words);
        let out = conn
            .run_batch(&conn.probed_line(&self.probe, &line), input, limit)
            .await?;
        let Some(body) = after_sentinel(&out.stdout) else {
            conn.check_session_limit(&out)?;
            conn.lose(&self.probe);
            return Err(ssh_error(&conn.label(), &out));
        };
        if !out.success() {
            return Err(ssh_error(&conn.label(), &out));
        }
        if !current() {
            return Err(io::Error::new(io::ErrorKind::NotConnected, SESSION_CHANGED));
        }
        log_unsynced(&conn.label(), &out.stderr);
        Ok(out.stdout.slice(out.stdout.len() - body.len()..))
    }

    async fn read(&self, entry: &Stat) -> io::Result<Bytes> {
        let count = (TRANSFER_CHUNK + 1).to_string();
        let script = format!(
            r#"file=$1; row=$({}) && [ "$row" = "$3" ] || fail "source changed during move"; {READ_HEAD}"#,
            self.probe.attributes.move_stamp()?
        );
        let bytes = self
            .run(
                &script,
                &[&count, &self.stamp],
                None,
                Some(TRANSFER_CHUNK as usize + (64 << 10)),
            )
            .await?;
        if entry.len != bytes.len() as u64 {
            return Err(io::Error::other("source changed during move"));
        }
        Ok(bytes)
    }

    async fn upload(&self, bytes: Bytes, cancel: &CancelToken) -> io::Result<String> {
        use std::hash::{BuildHasher as _, Hasher as _};
        // Never the folder of another ned: a stopped upload may not have made its own yet.
        let unique = std::hash::RandomState::new().build_hasher().finish();
        let folder = format!(".ned-move.{unique:016x}");
        let len = bytes.len().to_string();
        let sent = or_cancelled(cancel, self.run(UPLOAD, &[&folder, &len], Some(bytes), None)).await;
        // Cancellation can race a completed upload. Discard it before it takes the destination name.
        match sent.and_then(|_| super::ops::check_cancel(cancel)) {
            Ok(()) => Ok(folder),
            Err(err) => Err(self.discarded(&folder, err).await),
        }
    }

    async fn discard(&self, folder: &str) -> io::Result<()> {
        tokio::time::timeout(DISCARD_WAIT, self.run(DISCARD, &[folder], None, None))
            .await
            .unwrap_or_else(|_| {
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the host does not answer",
                ))
            })
            .map(drop)
    }

    async fn discarded(&self, folder: &str, err: io::Error) -> io::Error {
        match self.discard(folder).await {
            Ok(()) => err,
            Err(left) => {
                let place = self.name.with_path(&self.path.with_file_name(folder)).to_path();
                super::ops::left_behind(&err, &crate::path::into_shown(place), &left)
            }
        }
    }

    async fn publish(&self, folder: &str, mode: u32, remove: bool) -> io::Result<()> {
        let mode = format!("{:o}", mode & 0o777);
        // Only moves give up the source. As in WRITE_STAGED, log a copy's folder sync failure.
        let sync = if remove {
            r#"nsync_parent "$1""#
        } else {
            r#"nsync "${1%/*}/" || :"#
        };
        let published = if self.stamp.is_empty() {
            const NEW: &str = concat!(
                r#"d=${1%/*}/$2; tmp=$d/new; nclean() { rm -f -- "$tmp"; rmdir -- "$d"; }; trap nclean EXIT; "#,
                r#"chmod -- "$3" "$tmp" && nsync "$tmp" && nmove_new "$tmp" "$1" || exit 1; "#,
                r#"trap - EXIT; rmdir -- "$d" || exit 1; "#,
            );
            self.run(&format!("{NEW}{sync}"), &[folder, &mode], None, None)
                .await
        } else {
            let script = format!(
                concat!(
                    r#"dest=$1; parent=${{1%/*}}/; d=$parent$2; file=$d/old; tmp=$d/new; clean() {{ rm -f -- "$tmp"; "#,
                    r#"if npresent "$file"; then (nmove_new "$file" "$dest") || {{ echo "Original at $file" >&2; return; }}; fi; rmdir -- "$d"; }}; "#,
                    r#"trap clean EXIT; "#,
                    r#"nmv "$dest" "$file" || exit 1; row=$({}) && [ "$row" = "$3" ] || fail "destination changed during move"; "#,
                    r#"if [ -L "$file" ]; then chmod -- "$4" "$tmp"; else nmode "$file" "$tmp"; fi && "#,
                    r#"nsync "$tmp" && nmove_new "$tmp" "$dest" || exit 1; "#,
                    r#"trap - EXIT; rm -- "$file" && rmdir -- "$d" || exit 1; {}"#
                ),
                self.probe.attributes.move_stamp()?,
                sync,
            );
            self.run(&script, &[folder, &self.stamp, &mode], None, None).await
        };
        match published {
            Ok(_) => Ok(()),
            // The script removes the upload unless the connection was lost.
            Err(err) => Err(self.discarded(folder, err).await),
        }
    }

    fn require_cmp(&self) -> io::Result<()> {
        if !self.probe.tools.cmp {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the host has no cmp to check the moved file",
            ));
        }
        Ok(())
    }

    /// Compare bytes before unlinking because a rewrite can preserve size and mtime.
    /// A writer can still change bytes `cmp` has passed and restore mtime before the second check.
    async fn finish(&self, bytes: Option<Bytes>, snapshot: &str) -> io::Result<()> {
        self.require_cmp()?;
        let script = format!(
            concat!(
                r#"src=$1; d=$(mktemp -d "${{1%/*}}/.ned-move.XXXXXXXX") || exit 1; file=$d/entry; "#,
                r#"restore() {{ if npresent "$file"; then (nmove_new "$file" "$src") || {{ echo "Original at $file" >&2; return; }}; fi; rmdir -- "$d"; }}; "#,
                r#"trap restore EXIT; nmv "$src" "$file" || exit 1; "#,
                r#"verify() {{ row=$({}) && [ "$row" = "$2" ]; }}; "#,
                r#"copy=-; if [ -n "$3" ]; then copy=${{1%/*}}/$3/new; fi; "#,
                r#"verify "$@" && cmp -s "$file" "$copy" && verify "$@" || fail "source changed during move"; "#,
                r#"rm -- "$file" || exit 1; trap - EXIT; rmdir -- "$d" || :"#
            ),
            self.probe.attributes.move_stamp()?,
        );
        self.run(&script, &[&self.stamp, snapshot], bytes, None)
            .await
            .map(drop)
    }
}

struct Transfer {
    source: Option<RemoteMove>,
    destination: Option<RemoteMove>,
    entry: Stat,
    approved: Option<Approved>,
}

impl Transfer {
    /// After publication, finish removing the source even if cancelled.
    async fn carry_out(
        self,
        local: Arc<dyn Vfs>,
        from: PathBuf,
        to: PathBuf,
        cancel: CancelToken,
    ) -> io::Result<()> {
        if self.entry.len > TRANSFER_CHUNK {
            return self
                .in_chunks(local, &from, &to, chunks::Action::Move, &cancel)
                .await
                .map(drop);
        }
        let bytes = or_cancelled(&cancel, async {
            match &self.source {
                Some(remote) => remote.read(&self.entry).await,
                None => local.read_max(&from, TRANSFER_CHUNK).await,
            }
        })
        .await?;
        match &self.destination {
            Some(remote) => {
                let folder = remote.upload(bytes.clone(), &cancel).await?;
                remote.publish(&folder, self.entry.mode, true).await?;
            }
            None => {
                let mode = self.entry.mode;
                publish_local_move(&*local, &to, self.approved, mode, bytes.clone(), &cancel).await?;
            }
        }
        match self.source {
            Some(remote) => remote.finish(Some(bytes), "").await,
            None => finish_local_move(&*local, from, self.entry, Moved::Bytes(bytes)).await,
        }
    }
}

/// Prefer completed work when both branches are ready.
async fn or_cancelled<T>(cancel: &CancelToken, work: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    super::ops::check_cancel(cancel)?;
    tokio::select! {
        biased;
        done = work => done,
        () = cancel.cancelled() => Err(io::ErrorKind::Interrupted.into()),
    }
}

pub struct Routed {
    local: Arc<dyn Vfs>,
    remote: Arc<SshVfs>,
}

impl std::fmt::Debug for Routed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Routed")
            .field("remote", &self.remote)
            .finish_non_exhaustive()
    }
}

impl Routed {
    pub fn new(local: Arc<dyn Vfs>, remote: Arc<SshVfs>) -> Routed {
        Routed { local, remote }
    }

    pub fn remote(&self) -> &Arc<SshVfs> {
        &self.remote
    }

    fn merge_answers<T>(
        ri: Vec<usize>,
        remote: Vec<io::Result<T>>,
        li: Vec<usize>,
        local: Vec<io::Result<T>>,
    ) -> io::Result<Vec<io::Result<T>>> {
        if remote.len() != ri.len() || local.len() != li.len() {
            return Err(io::Error::other("incomplete file metadata"));
        }
        let mut results: Vec<_> = ri
            .into_iter()
            .zip(remote)
            .chain(li.into_iter().zip(local))
            .collect();
        results.sort_unstable_by_key(|(i, _)| *i);
        Ok(results.into_iter().map(|(_, answer)| answer).collect())
    }

    fn of(&self, p: &Path) -> &dyn Vfs {
        if is_remote(p) { &*self.remote } else { &*self.local }
    }

    fn shared(&self, a: &Path, b: &Path) -> Option<&dyn Vfs> {
        same_host(a, b).then(|| self.of(a))
    }

    async fn move_entry(&self, path: &Path) -> io::Result<(Option<RemoteMove>, Option<Stat>)> {
        if is_remote(path) {
            let (remote, stat) = RemoteMove::inspect(self.remote.shared.target(path)?).await?;
            Ok((Some(remote), stat))
        } else {
            Ok((None, super::if_present(move_stat(&*self.local, path).await)?))
        }
    }

    async fn move_across(
        &self,
        from: &Path,
        to: &Path,
        overwrite: bool,
        cancel: &CancelToken,
    ) -> io::Result<()> {
        let transfer = or_cancelled(cancel, self.inspect_move(from, to, overwrite)).await?;
        // Dropping the waiter cancels the move but any claim must still be completed or restored.
        let stop = cancel.child();
        let _on_drop = super::local::CancelOnDrop(stop.clone());
        let carried = transfer.carry_out(Arc::clone(&self.local), from.to_owned(), to.to_owned(), stop);
        let rt = &self.remote.shared.config.rt;
        rt.spawn(carried).await.map_err(io::Error::other)?
    }

    async fn inspect_move(&self, from: &Path, to: &Path, overwrite: bool) -> io::Result<Transfer> {
        let (source, entry) = self.move_entry(from).await?;
        let entry = entry.ok_or(io::ErrorKind::NotFound)?;
        let (destination, target) = self.move_entry(to).await?;
        if !overwrite && target.is_some() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        if destination
            .as_ref()
            .is_some_and(|remote| !remote.probe.tools.sync_file)
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "this host cannot sync its folder. Kept the source.",
            ));
        }
        if entry.kind == FileKind::Symlink || target.as_ref().is_some_and(|s| s.kind == FileKind::Symlink) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "cannot move a symbolic link between hosts",
            ));
        }
        check_across(&entry)?;
        if entry.kind != FileKind::File || target.as_ref().is_some_and(|s| s.kind != FileKind::File) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let approved = match destination {
            Some(_) => None,
            None => approve(&*self.local, to, target).await?,
        };
        Ok(Transfer {
            source,
            destination,
            entry,
            approved,
        })
    }

    async fn copy_across(
        &self,
        from: &Path,
        to: &Path,
        o: CopyOpts,
        cancel: &CancelToken,
    ) -> io::Result<Copied> {
        let source = self.of(from);
        let stat = or_cancelled(cancel, async {
            if o.recursive {
                source.lstat(from).await
            } else {
                source.stat(from).await
            }
        })
        .await?;
        if stat.kind == FileKind::Symlink {
            return self
                .copy_link_across(from, to, o.overwrite, cancel)
                .await
                .map(Copied::complete);
        }
        check_across(&stat)?;
        if stat.kind != FileKind::File {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is a special file", from.display()),
            ));
        }
        if !o.overwrite && super::if_present(or_cancelled(cancel, self.of(to).stat(to)).await)?.is_some() {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "File exists"));
        }
        if stat.len > TRANSFER_CHUNK {
            return self.copy_in_chunks(from, to, stat, o.overwrite, cancel).await;
        }
        let bytes = or_cancelled(cancel, source.read_max(from, TRANSFER_CHUNK)).await?;
        let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        self.write_across(to, o.overwrite, stat.mode, bytes, cancel)
            .await?;
        Ok(Copied::complete(len))
    }

    async fn copy_link_across(
        &self,
        from: &Path,
        to: &Path,
        overwrite: bool,
        cancel: &CancelToken,
    ) -> io::Result<u64> {
        let found = or_cancelled(cancel, async {
            Ok(self.of(from).lstat_many(vec![from.to_owned()]).await)
        })
        .await?;
        let target = found
            .into_iter()
            .flatten()
            .find_map(|entry| entry.link_target)
            .ok_or_else(|| io::Error::other(format!("cannot read the link {}", from.display())))?;
        // An absolute path of Windows names nothing on a Unix host, nor the other way round.
        let foreign = cfg!(windows) && is_remote(from) != is_remote(to) && target.has_root();
        if foreign || is_unnameable_in(&target, crate::path::Style::HOST) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "the target of the link {} cannot be written there",
                    from.display()
                ),
            ));
        }
        let target = crate::path::into_shown(target);
        super::ops::check_cancel(cancel)?;
        let destination = self.of(to);
        if overwrite {
            destination.replace_symlink(&target, to).await?;
        } else {
            destination.symlink(&target, to).await?;
        }
        Ok(0)
    }

    async fn write_across(
        &self,
        to: &Path,
        overwrite: bool,
        mode: u32,
        bytes: Bytes,
        cancel: &CancelToken,
    ) -> io::Result<()> {
        if is_remote(to) {
            let how = if overwrite { "over" } else { "new" };
            // The host puts the whole copy in place or removes what it got, also after ned stops waiting.
            return or_cancelled(cancel, self.remote.write_staged(to, bytes, Some(mode), how)).await;
        }
        super::ops::check_cancel(cancel)?;
        if overwrite {
            replace_local(&*self.local, to, mode, bytes, cancel).await
        } else {
            self.local.write_exclusive(to, bytes, Some(mode)).await
        }
    }

    fn split(paths: Vec<PathBuf>) -> [(Vec<usize>, Vec<PathBuf>); 2] {
        let mut remote = (Vec::new(), Vec::new());
        let mut local = (Vec::new(), Vec::new());
        for (i, path) in paths.into_iter().enumerate() {
            let side = if is_remote(&path) { &mut remote } else { &mut local };
            side.0.push(i);
            side.1.push(path);
        }
        [remote, local]
    }
}

impl Vfs for Routed {
    fn read(&self, p: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
        self.of(p).read(p)
    }

    fn read_max(&self, p: &Path, limit: u64) -> BoxFuture<'_, io::Result<Bytes>> {
        self.of(p).read_max(p, limit)
    }

    fn read_head(&self, p: &Path, limit: u64) -> BoxFuture<'_, io::Result<(Bytes, bool)>> {
        self.of(p).read_head(p, limit)
    }

    fn read_at(&self, p: &Path, offset: u64, len: u64) -> BoxFuture<'_, io::Result<Bytes>> {
        self.of(p).read_at(p, offset, len)
    }

    fn open_reader(&self, p: &Path) -> BoxFuture<'_, io::Result<Box<dyn SeekRead>>> {
        self.of(p).open_reader(p)
    }

    fn write_new(&self, p: &Path, data: Bytes, mode: u32) -> BoxFuture<'_, io::Result<()>> {
        self.of(p).write_new(p, data, mode)
    }

    fn write_exclusive_buffered(&self, path: &Path, data: Bytes, mode: u32) -> BoxFuture<'_, io::Result<()>> {
        self.of(path).write_exclusive_buffered(path, data, mode)
    }

    fn stage_sparse(&self, path: &Path, mode: u32) -> BoxFuture<'_, io::Result<super::atomic::SparseFile>> {
        self.of(path).stage_sparse(path, mode)
    }

    fn entry_count(&self, dir: &Path, at_most: usize) -> BoxFuture<'_, io::Result<usize>> {
        self.of(dir).entry_count(dir, at_most)
    }

    fn dir_children(&self, dir: &Path) -> BoxFuture<'_, io::Result<DirChildren>> {
        self.of(dir).dir_children(dir)
    }

    fn stat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
        self.of(p).stat(p)
    }

    fn lstat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
        self.of(p).lstat(p)
    }

    fn lstat_many_checked(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, io::Result<Vec<io::Result<Stat>>>> {
        if !paths.iter().any(|p| is_remote(p)) {
            return self.local.lstat_many_checked(paths);
        }
        if paths.iter().all(|p| is_remote(p)) {
            return self.remote.lstat_many_checked(paths);
        }
        Box::pin(async move {
            let [(ri, rp), (li, lp)] = Self::split(paths);
            let (remote, local) = futures_util::future::try_join(
                self.remote.lstat_many_checked(rp),
                self.local.lstat_many_checked(lp),
            )
            .await?;
            Self::merge_answers(ri, remote, li, local)
        })
    }

    fn entry_ids(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, io::Result<Vec<io::Result<EntryId>>>> {
        if !paths.iter().any(|p| is_remote(p)) {
            return self.local.entry_ids(paths);
        }
        if paths.iter().all(|p| is_remote(p)) {
            return self.remote.entry_ids(paths);
        }
        Box::pin(async move {
            let [(ri, rp), (li, lp)] = Self::split(paths);
            let (remote, local) =
                futures_util::future::try_join(self.remote.entry_ids(rp), self.local.entry_ids(lp)).await?;
            Self::merge_answers(ri, remote, li, local)
        })
    }

    fn stat_many_checked(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, io::Result<Vec<io::Result<Stat>>>> {
        if !paths.iter().any(|p| is_remote(p)) {
            return self.local.stat_many_checked(paths);
        }
        Box::pin(async move {
            let [(ri, rp), (li, lp)] = Self::split(paths);
            let (remote, local) = futures_util::future::try_join(
                self.remote.stat_many_checked(rp),
                self.local.stat_many_checked(lp),
            )
            .await?;
            Self::merge_answers(ri, remote, li, local)
        })
    }

    fn stat_many(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, Vec<Option<Stat>>> {
        if !paths.iter().any(|p| is_remote(p)) {
            return self.local.stat_many(paths);
        }
        Box::pin(async move {
            let mut out = vec![None; paths.len()];
            let [(ri, rp), (li, lp)] = Self::split(paths);
            let (remote, local) =
                futures_util::future::join(self.remote.stat_many(rp), self.local.stat_many(lp)).await;
            for (i, stat) in ri.into_iter().zip(remote).chain(li.into_iter().zip(local)) {
                out[i] = stat;
            }
            out
        })
    }

    fn lstat_many(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, Vec<Option<DirEntry>>> {
        if !paths.iter().any(|p| is_remote(p)) {
            return self.local.lstat_many(paths);
        }
        Box::pin(async move {
            let mut out = vec![None; paths.len()];
            let [(ri, rp), (li, lp)] = Self::split(paths);
            let (remote, local) =
                futures_util::future::join(self.remote.lstat_many(rp), self.local.lstat_many(lp)).await;
            for (i, entry) in ri.into_iter().zip(remote).chain(li.into_iter().zip(local)) {
                out[i] = entry;
            }
            out
        })
    }

    fn writable(&self, p: &Path) -> BoxFuture<'_, io::Result<bool>> {
        self.of(p).writable(p)
    }

    fn canonicalize(&self, p: &Path) -> BoxFuture<'_, io::Result<PathBuf>> {
        self.of(p).canonicalize(p)
    }

    fn free_space(&self, dir: &Path) -> BoxFuture<'_, io::Result<u64>> {
        self.of(dir).free_space(dir)
    }

    fn list_dir(&self, p: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
        self.of(p).list_dir(p)
    }

    fn list_for_completion(&self, p: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
        self.of(p).list_for_completion(p)
    }

    fn save(&self, p: &Path, data: Bytes, request: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
        self.of(p).save(p, data, request)
    }

    fn write_exclusive(&self, path: &Path, data: Bytes, mode: Option<u32>) -> BoxFuture<'_, io::Result<()>> {
        self.of(path).write_exclusive(path, data, mode)
    }

    fn sync_parent(&self, path: &Path) -> BoxFuture<'_, io::Result<()>> {
        self.of(path).sync_parent(path)
    }

    fn move_new(&self, from: &Path, to: &Path) -> BoxFuture<'_, io::Result<()>> {
        if let Some(vfs) = self.shared(from, to) {
            return vfs.move_new(from, to);
        }
        let (from, to) = (from.to_owned(), to.to_owned());
        Box::pin(async move { self.move_across(&from, &to, false, &CancelToken::never()).await })
    }

    fn publish_staged(&self, from: &Path, to: &Path) -> BoxFuture<'_, io::Result<()>> {
        match self.shared(from, to) {
            Some(vfs) => vfs.publish_staged(from, to),
            None => Box::pin(std::future::ready(Err(across_hosts()))),
        }
    }

    fn remove_stage(&self, dir: &Path) -> BoxFuture<'_, io::Result<()>> {
        self.of(dir).remove_stage(dir)
    }

    fn create_direct(&self, path: &Path, kind: FileKind) -> BoxFuture<'_, io::Result<()>> {
        self.of(path).create_direct(path, kind)
    }

    fn rename_known(&self, from: &Path, to: &Path, known: &Stat) -> BoxFuture<'_, io::Result<()>> {
        match self.shared(from, to) {
            Some(vfs) => vfs.rename_known(from, to, known),
            None => Box::pin(std::future::ready(Err(across_hosts()))),
        }
    }

    fn can_rename_known(&self, path: &Path) -> BoxFuture<'_, io::Result<()>> {
        self.of(path).can_rename_known(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> BoxFuture<'_, io::Result<()>> {
        if let Some(vfs) = self.shared(from, to) {
            return vfs.rename(from, to);
        }
        let (from, to) = (from.to_path_buf(), to.to_path_buf());
        Box::pin(async move { self.move_across(&from, &to, true, &CancelToken::never()).await })
    }

    fn move_cancellable(
        &self,
        from: &Path,
        to: &Path,
        overwrite: bool,
        cancel: CancelToken,
    ) -> BoxFuture<'_, io::Result<Option<EntryId>>> {
        if let Some(vfs) = self.shared(from, to) {
            return vfs.move_cancellable(from, to, overwrite, cancel);
        }
        let (from, to) = (from.to_owned(), to.to_owned());
        Box::pin(async move {
            self.move_across(&from, &to, overwrite, &cancel)
                .await
                .map(|()| None)
        })
    }

    fn copy(&self, from: &Path, to: &Path, o: CopyOpts) -> BoxFuture<'_, io::Result<u64>> {
        if let Some(vfs) = self.shared(from, to) {
            return vfs.copy(from, to, o);
        }
        let (from, to) = (from.to_path_buf(), to.to_path_buf());
        Box::pin(async move {
            self.copy_across(&from, &to, o, &CancelToken::never())
                .await
                .map(|copy| copy.bytes)
        })
    }

    fn remove(&self, p: &Path, o: RemoveOpts) -> BoxFuture<'_, io::Result<()>> {
        self.of(p).remove(p, o)
    }

    fn create_file(&self, p: &Path) -> BoxFuture<'_, io::Result<()>> {
        self.of(p).create_file(p)
    }

    fn remove_file(&self, p: &Path) -> BoxFuture<'_, io::Result<()>> {
        self.of(p).remove_file(p)
    }

    fn remove_known(&self, p: &Path, known: &Stat) -> BoxFuture<'_, io::Result<()>> {
        self.of(p).remove_known(p, known)
    }

    fn remove_empty_dir(&self, p: &Path) -> BoxFuture<'_, io::Result<()>> {
        self.of(p).remove_empty_dir(p)
    }

    fn remove_entry(&self, p: &Path, entry: &EntryId, cancel: CancelToken) -> BoxFuture<'_, io::Result<()>> {
        self.of(p).remove_entry(p, entry, cancel)
    }

    fn copy_cancellable(
        &self,
        from: &Path,
        to: &Path,
        o: CopyOpts,
        cancel: CancelToken,
    ) -> BoxFuture<'_, io::Result<Copied>> {
        if let Some(vfs) = self.shared(from, to) {
            return vfs.copy_cancellable(from, to, o, cancel);
        }
        let (from, to) = (from.to_owned(), to.to_owned());
        Box::pin(async move { self.copy_across(&from, &to, o, &cancel).await })
    }

    fn create_dir_all(&self, p: &Path) -> BoxFuture<'_, io::Result<()>> {
        self.of(p).create_dir_all(p)
    }

    fn set_permissions(&self, p: &Path, mode: u32) -> BoxFuture<'_, io::Result<()>> {
        self.of(p).set_permissions(p, mode)
    }

    fn attributes(&self, p: &Path) -> Attributes {
        self.of(p).attributes(p)
    }

    fn owner_names(&self, dir: &Path, uids: Vec<u32>, gids: Vec<u32>) -> BoxFuture<'_, Option<OwnerNames>> {
        self.of(dir).owner_names(dir, uids, gids)
    }

    fn symlink(&self, target: &Path, link: &Path) -> BoxFuture<'_, io::Result<()>> {
        self.of(link).symlink(target, link)
    }

    fn replace_symlink(&self, target: &Path, link: &Path) -> BoxFuture<'_, io::Result<()>> {
        self.of(link).replace_symlink(target, link)
    }

    fn junction(&self, target: &Path, link: &Path, overwrite: bool) -> BoxFuture<'_, io::Result<()>> {
        match self.shared(target, link) {
            Some(vfs) => vfs.junction(target, link, overwrite),
            None => Box::pin(std::future::ready(Err(across_hosts()))),
        }
    }

    fn hard_link(&self, target: &Path, link: &Path) -> BoxFuture<'_, io::Result<()>> {
        match self.shared(target, link) {
            Some(vfs) => vfs.hard_link(target, link),
            None => Box::pin(std::future::ready(Err(across_hosts()))),
        }
    }

    fn trash_entry(&self, p: &Path, entry: &EntryId) -> BoxFuture<'_, io::Result<()>> {
        self.of(p).trash_entry(p, entry)
    }
}

/// Dropping the future ends the program and its children.
pub(crate) async fn run_program(cmd: SpawnCommand) -> io::Result<Output> {
    run::collect(cmd, None, usize::MAX).await
}

#[cfg(unix)]
mod run {
    use std::os::fd::OwnedFd;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::unix::pipe;
    use tokio::sync::watch;

    use super::{Bytes, DRAIN_GRACE, Output, STDERR_LIMIT};
    use crate::proc::spawn::imp::Io;
    use crate::proc::{GroupSignal, PipeSetup, SpawnCommand, SpawnIo, Spawner, Stderr};

    /// If output exceeds the limit, kill the process group without waiting for its other pipes.
    pub(super) async fn collect(
        cmd: SpawnCommand,
        input: Option<Bytes>,
        limit: usize,
    ) -> std::io::Result<Output> {
        let setup = PipeSetup {
            stdin: input.is_some(),
            stdout: true,
            stderr: Stderr::Pipe,
            ..PipeSetup::default()
        };
        let mut child = Spawner::global()?.spawn(cmd, SpawnIo::Pipes(setup)).await?;
        let group = child.group();
        let Some(Io::Pipes {
            stdin,
            stdout,
            stderr,
        }) = child.take_io().map(|io| io.0)
        else {
            return Err(std::io::Error::other("ssh started without its pipes"));
        };
        let (exited_tx, exited) = watch::channel(false);
        let waiting = async {
            let exit = child.wait().await;
            let _ = exited_tx.send(true);
            exit
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let reading = async {
            let write = write_all(stdin, input);
            let read_out = async {
                if drain(stdout, &mut out, limit, exited.clone()).await {
                    let _ = group.signal(GroupSignal::Kill);
                }
            };
            let read_err = drain(stderr, &mut err, STDERR_LIMIT, exited.clone());
            tokio::join!(write, read_out, read_err);
        };
        let (exit, ()) = tokio::join!(waiting, reading);
        Ok(Output {
            status: exit?,
            stdout: Bytes::from(out),
            stderr: Bytes::from(err),
        })
    }

    #[tokio::test]
    async fn excess_output_stops_a_child_that_holds_stderr_and_never_reads() {
        let cmd = SpawnCommand {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "printf excess; exec sleep 30".into()],
            cwd: std::env::temp_dir(),
            env: vec![("PATH".into(), "/bin:/usr/bin".into())],
            session: crate::proc::Session::Group,
            raw_args: false,
        };
        let output = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            collect(cmd, Some(Bytes::from(vec![1; 1 << 20])), 1),
        )
        .await
        .expect("killed before pipe drain")
        .expect("run");
        assert_eq!(output.stdout, "e");
        assert!(!output.success());
    }

    /// The exit status covers a child that stops reading early.
    async fn write_all(stdin: Option<OwnedFd>, input: Option<Bytes>) {
        let (Some(fd), Some(input)) = (stdin, input) else {
            return;
        };
        let Ok(mut pipe) = pipe::Sender::from_owned_fd(fd) else {
            return;
        };
        let _ = pipe.write_all(&input).await;
    }

    /// A background master may keep the pipe open. `true` means the output exceeded `limit`.
    async fn drain(
        fd: Option<OwnedFd>,
        buf: &mut Vec<u8>,
        limit: usize,
        mut exited: watch::Receiver<bool>,
    ) -> bool {
        let Some(Ok(mut pipe)) = fd.map(pipe::Receiver::from_owned_fd) else {
            return false;
        };
        let mut chunk = vec![0; 16 << 10];
        loop {
            let read = if *exited.borrow() {
                match tokio::time::timeout(DRAIN_GRACE, pipe.read(&mut chunk)).await {
                    Ok(read) => read,
                    Err(_) => return false,
                }
            } else {
                tokio::select! {
                    read = pipe.read(&mut chunk) => read,
                    changed = exited.changed() => {
                        if changed.is_err() {
                            return false;
                        }
                        continue;
                    }
                }
            };
            let n = match read {
                Ok(0) | Err(_) => return false,
                Ok(n) => n,
            };
            let room = limit.saturating_sub(buf.len());
            buf.extend_from_slice(&chunk[..n.min(room)]);
            if n > room {
                return true;
            }
        }
    }
}

#[cfg(windows)]
mod run {
    //! Windows pipes have no readiness to await, so each pipe gets a thread.

    use std::io::{Read as _, Write as _};
    use std::os::windows::io::OwnedHandle;

    use tokio::sync::{oneshot, watch};

    use super::{Bytes, DRAIN_GRACE, Output, STDERR_LIMIT};
    use crate::proc::spawn::imp::Io;
    use crate::proc::{GroupSignal, PipeSetup, SpawnCommand, SpawnIo, Spawner, Stderr};

    pub(super) async fn collect(
        cmd: SpawnCommand,
        input: Option<Bytes>,
        limit: usize,
    ) -> std::io::Result<Output> {
        let setup = PipeSetup {
            stdin: input.is_some(),
            stdout: true,
            stderr: Stderr::Pipe,
            ..PipeSetup::default()
        };
        let mut child = Spawner::global()?.spawn(cmd, SpawnIo::Pipes(setup)).await?;
        let group = child.group();
        let Some(Io::Pipes {
            stdin,
            stdout,
            stderr,
        }) = child.take_io().map(|io| io.0)
        else {
            return Err(std::io::Error::other("the program started without its pipes"));
        };
        if let (Some(stdin), Some(input)) = (stdin, input) {
            // A child that stops reading early is no error here (its status tells).
            std::thread::spawn(move || {
                let _ = std::fs::File::from(stdin).write_all(&input);
            });
        }
        let out = read(stdout, limit);
        let err = read(stderr, STDERR_LIMIT);
        let (exited_tx, mut exited) = watch::channel(false);
        let waiting = async {
            let exit = child.wait().await;
            let _ = exited_tx.send(true);
            exit
        };
        let reading = async {
            let both = async {
                let (out, cut) = out.await.unwrap_or_default();
                if cut {
                    // A full pipe would block the child.
                    let _ = group.signal(GroupSignal::Kill);
                }
                (out, err.await.unwrap_or_default().0)
            };
            tokio::pin!(both);
            tokio::select! {
                read = &mut both => read,
                () = async {
                    let _ = exited.wait_for(|done| *done).await;
                    tokio::time::sleep(DRAIN_GRACE).await;
                } => {
                    // A descendant may still hold the pipes open.
                    let _ = group.signal(GroupSignal::Kill);
                    both.await
                }
            }
        };
        let (exit, (out, err)) = tokio::join!(waiting, reading);
        Ok(Output {
            status: exit?,
            stdout: Bytes::from(out),
            stderr: Bytes::from(err),
        })
    }

    fn read(pipe: Option<OwnedHandle>, limit: usize) -> oneshot::Receiver<(Vec<u8>, bool)> {
        let (tx, rx) = oneshot::channel();
        let Some(pipe) = pipe else {
            let _ = tx.send((Vec::new(), false));
            return rx;
        };
        std::thread::spawn(move || {
            let mut file = std::fs::File::from(pipe);
            let mut buf = Vec::new();
            let mut chunk = vec![0; 16 << 10];
            let cut = loop {
                let n = match file.read(&mut chunk) {
                    Ok(0) | Err(_) => break false,
                    Ok(n) => n,
                };
                let room = limit.saturating_sub(buf.len());
                buf.extend_from_slice(&chunk[..n.min(room)]);
                if n > room {
                    break true;
                }
            };
            let _ = tx.send((buf, cut));
        });
        rx
    }
}

#[cfg(not(any(unix, windows)))]
mod run {
    use super::{Bytes, Output};
    use crate::proc::SpawnCommand;

    pub(super) async fn collect(
        _cmd: SpawnCommand,
        _input: Option<Bytes>,
        _limit: usize,
    ) -> std::io::Result<Output> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "remote files are not supported on this platform yet",
        ))
    }
}

#[cfg(test)]
mod local_move_tests {
    use super::*;

    #[test]
    fn cross_host_folder_transfers_explain_how_to_copy_the_contents() {
        let mut entry = Stat {
            kind: FileKind::Dir,
            ..Stat::default()
        };
        let err = check_across(&entry).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        let reason = err.to_string();
        assert!(
            reason.contains("cannot copy or move") && reason.contains("Pack it"),
            "{err}"
        );
        entry.kind = FileKind::File;
        assert!(check_across(&entry).is_ok());
    }

    fn local() -> Arc<dyn Vfs> {
        let pool = ned_base::CpuPool::new(ned_base::PoolConfig {
            cpu_permits: 1,
            io_workers: 1,
        });
        Arc::new(crate::fs::LocalVfs::new(pool))
    }

    pub(super) enum Failure {
        RemoveReplaced,
        #[cfg(unix)]
        Sync,
    }

    pub(super) struct FailingMove(pub(super) Arc<dyn Vfs>, pub(super) Failure);

    impl Vfs for FailingMove {
        fn read(&self, p: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
            self.0.read(p)
        }

        fn stat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
            self.0.stat(p)
        }

        fn lstat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
            self.0.lstat(p)
        }

        fn list_dir(&self, p: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
            self.0.list_dir(p)
        }

        fn save(&self, p: &Path, data: Bytes, r: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
            self.0.save(p, data, r)
        }

        fn move_new(&self, from: &Path, to: &Path) -> BoxFuture<'_, io::Result<()>> {
            self.0.move_new(from, to)
        }

        fn stage_file(&self, path: &Path, data: Bytes, mode: u32) -> BoxFuture<'_, io::Result<()>> {
            self.0.stage_file(path, data, mode)
        }

        fn sync_parent(&self, path: &Path) -> BoxFuture<'_, io::Result<()>> {
            #[cfg(unix)]
            if matches!(self.1, Failure::Sync) {
                let err = io::Error::from_raw_os_error(libc::EIO);
                return Box::pin(std::future::ready(Err(super::super::atomic::unsynced(
                    path, &err,
                ))));
            }
            self.0.sync_parent(path)
        }

        fn open_reader(&self, p: &Path) -> BoxFuture<'_, io::Result<Box<dyn SeekRead>>> {
            self.0.open_reader(p)
        }

        fn remove_file(&self, p: &Path) -> BoxFuture<'_, io::Result<()>> {
            if matches!(self.1, Failure::RemoveReplaced) && p.to_string_lossy().contains("previous") {
                return Box::pin(std::future::ready(Err(io::ErrorKind::PermissionDenied.into())));
            }
            self.0.remove_file(p)
        }
    }

    /// Windows infers execute bits from the extension, which the temporary name loses.
    #[tokio::test]
    async fn a_program_file_is_claimed_as_itself_when_it_moves_between_hosts() {
        let dir = crate::test_tools::Scratch::new("ssh-program-claim").unwrap();
        let fs = local();
        let source = dir.join("build.cmd");
        std::fs::write(&source, "@echo off").unwrap();
        let original = move_stat(&*fs, &source).await.unwrap();
        finish_local_move(
            &*fs,
            source.clone(),
            original,
            Moved::Bytes(Bytes::from_static(b"@echo off")),
        )
        .await
        .unwrap();
        assert!(!source.exists());
        let destination = dir.join("run.cmd");
        std::fs::write(&destination, "old").unwrap();
        let old = move_stat(&*fs, &destination).await.unwrap();
        let approved = approve(&*fs, &destination, Some(old.clone())).await.unwrap();
        publish_local_move(
            &*fs,
            &destination,
            approved,
            old.mode,
            Bytes::from_static(b"new"),
            &CancelToken::never(),
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), b"new");
        let left = std::fs::read_dir(&*dir)
            .unwrap()
            .filter(|entry| {
                !super::super::ops::attribute_companion(&dir, &entry.as_ref().unwrap().file_name())
            })
            .count();
        assert_eq!(left, 1);
    }

    #[tokio::test]
    async fn a_replaced_destination_that_cannot_be_removed_does_not_fail_the_move() {
        let dir = crate::test_tools::Scratch::new("ssh-keeps-replaced").unwrap();
        let fs = FailingMove(local(), Failure::RemoveReplaced);
        let destination = dir.join("notes.txt");
        std::fs::write(&destination, "old").unwrap();
        let old = move_stat(&fs, &destination).await.unwrap();
        let approved = approve(&fs, &destination, Some(old.clone())).await.unwrap();
        publish_local_move(
            &fs,
            &destination,
            approved,
            old.mode,
            Bytes::from_static(b"new"),
            &CancelToken::never(),
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), b"new");
    }

    struct Meanwhile<F>(Arc<dyn Vfs>, F);

    impl<F: Fn() + Send + Sync> Vfs for Meanwhile<F> {
        fn read(&self, p: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
            self.0.read(p)
        }

        fn stat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
            self.0.stat(p)
        }

        fn lstat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
            self.0.lstat(p)
        }

        fn list_dir(&self, p: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
            self.0.list_dir(p)
        }

        fn save(&self, p: &Path, data: Bytes, m: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
            (self.1)();
            self.0.save(p, data, m)
        }

        fn stage_file(&self, path: &Path, data: Bytes, mode: u32) -> BoxFuture<'_, io::Result<()>> {
            (self.1)();
            self.0.stage_file(path, data, mode)
        }

        fn sync_parent(&self, path: &Path) -> BoxFuture<'_, io::Result<()>> {
            self.0.sync_parent(path)
        }

        fn rename(&self, from: &Path, to: &Path) -> BoxFuture<'_, io::Result<()>> {
            self.0.rename(from, to)
        }

        fn move_new(&self, from: &Path, to: &Path) -> BoxFuture<'_, io::Result<()>> {
            self.0.move_new(from, to)
        }

        fn remove_file(&self, p: &Path) -> BoxFuture<'_, io::Result<()>> {
            self.0.remove_file(p)
        }
    }

    #[tokio::test]
    async fn a_link_put_there_during_a_copy_from_a_host_is_replaced_itself() {
        let dir = crate::test_tools::Scratch::new("ssh-late-link").unwrap();
        let (to, outside) = (dir.join("notes.txt"), dir.join("outside"));
        std::fs::write(&to, "old").unwrap();
        std::fs::write(&outside, "valuable").unwrap();
        if !crate::test_tools::symlink_or_skip(&outside, dir.join("probe")) {
            return;
        }
        let fs = Meanwhile(local(), || {
            std::fs::remove_file(&to).unwrap();
            assert!(crate::test_tools::symlink_or_skip(&outside, &to));
        });
        replace_local(&fs, &to, 0o644, Bytes::from_static(b"new"), &CancelToken::never())
            .await
            .unwrap();
        assert!(!to.is_symlink());
        assert_eq!(std::fs::read(&to).unwrap(), b"new");
        assert_eq!(std::fs::read(&outside).unwrap(), b"valuable");
    }

    /// On FAT and exFAT the claim changes the ID, forcing a byte comparison.
    #[tokio::test]
    async fn a_destination_replaced_with_the_same_size_and_time_stays() {
        let dir = crate::test_tools::Scratch::new("ssh-replaced-destination").unwrap();
        let fs = local();
        let destination = dir.join("notes.txt");
        std::fs::write(&destination, "old").unwrap();
        let old = move_stat(&*fs, &destination).await.unwrap();
        let approved = approve(&*fs, &destination, Some(old.clone())).await.unwrap();
        let saved = dir.join("saved");
        std::fs::write(&saved, "own").unwrap();
        super::super::ops::set_file_time(&saved, old.mtime.unwrap()).unwrap();
        std::fs::rename(&saved, &destination).unwrap();
        let result = publish_local_move(
            &*fs,
            &destination,
            approved,
            old.mode,
            Bytes::from_static(b"new"),
            &CancelToken::never(),
        )
        .await;
        assert!(result.is_err(), "{result:?}");
        assert_eq!(std::fs::read(&destination).unwrap(), b"own");
        let left = std::fs::read_dir(&*dir)
            .unwrap()
            .filter(|entry| {
                !super::super::ops::attribute_companion(&dir, &entry.as_ref().unwrap().file_name())
            })
            .count();
        assert_eq!(left, 1);
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    fn name(text: &str) -> Option<RemoteName> {
        RemoteName::parse(Path::new(text))
    }

    #[test]
    fn remote_names_read_and_print_as_tramp_writes_them() {
        let plain = name("/ssh:host:/etc/hosts").expect("a remote name");
        assert_eq!(plain.hops(), [Hop::new("ssh", None, "host", None)]);
        assert_eq!(plain.path(), Path::new("/etc/hosts"));
        assert_eq!(plain.prefix(), "/ssh:host:");
        let full = name("/ssh:me@db.example#2222:~/notes.txt").expect("a remote name");
        assert_eq!(
            full.last_hop(),
            &Hop::new("ssh", Some("me"), "db.example", Some(2222))
        );
        assert_eq!(full.to_path(), Path::new("/ssh:me@db.example#2222:~/notes.txt"));
        let six = name("/ssh:[::1]#22:/x").expect("an IPv6 host");
        assert_eq!(six.last_hop().host(), "::1");
        assert_eq!(six.to_path(), Path::new("/ssh:[::1]#22:/x"));
        let jump = name("/ssh:gate|ssh:u@inner:/srv").expect("two hops");
        assert_eq!(jump.hops().len(), 2);
        assert_eq!(jump.key().prefix(), "/ssh:gate|ssh:u@inner:");
        let root = name("/ssh:host:").expect("the host's root");
        assert_eq!(root.path(), Path::new(""));
        assert_eq!(root.to_path(), Path::new("/ssh:host:"));
        assert_eq!(
            Path::new("/ssh:host:/etc").parent(),
            Some(Path::new("/ssh:host:")),
            "the root is a top directory's parent"
        );
        let locals = [
            "/etc/hosts",
            "/ssh/x",
            "/foo:bar:/x",
            "ssh:host:/x",
            "/ssh::/x",
            "/ssh:h",
            "/ssh:h/x:/y",
            "/ssh:h#port:/x",
            "/ssh:@h:/x",
        ];
        for local in locals {
            assert!(name(local).is_none(), "{local} is local");
            assert!(!is_remote(Path::new(local)), "{local} is local to the router too");
        }
        assert!(is_remote(Path::new("/ssh:host:/etc/hosts")));
        assert_eq!(
            plain.with_path(Path::new("/tmp/a b")).to_path(),
            Path::new("/ssh:host:/tmp/a b")
        );
    }

    #[test]
    fn a_hop_ssh_would_not_take_as_a_name_leaves_a_local_path() {
        let bad = [
            "$(id)",
            "`id`",
            "a;id",
            "a&id",
            "a b",
            "a\tb",
            "a\nb",
            "a'b",
            "a\"b",
            "a>b",
            "a{b,c}",
            "a,b",
            "a*",
            "a\\b",
            "-oProxyCommand=id",
            "[$(id>/x)]",
            "[a|b]",
            "[a:b;id]",
            "gate%h",
        ];
        for host in bad {
            for text in [
                format!("/ssh:{host}:/x"),
                format!("/ssh:{host}|ssh:inner:/x"),
                format!("/ssh:gate|ssh:{host}|ssh:inner:/x"),
                format!("/ssh:gate|ssh:{host}:/x"),
            ] {
                assert!(name(&text).is_none(), "{text:?}");
                assert!(!is_remote(Path::new(&text)), "{text:?}");
                assert_eq!(path_start(&text), None, "{text:?}");
            }
        }
        for user in [
            "$(id)",
            "`id`",
            "a;id",
            "a b",
            "a\nb",
            "-oProxyCommand=id",
            "a\\",
            "[$(id>/x)]",
        ] {
            for text in [
                format!("/ssh:{user}@h:/x"),
                format!("/ssh:{user}@gate|ssh:inner:/x"),
                format!("/ssh:gate|ssh:{user}@inner:/x"),
            ] {
                assert!(name(&text).is_none(), "{text:?}");
            }
        }
        // In a jump user, SSH expands `%` and the shell interprets `\`.
        for user in ["DOMAIN\\me", "me%h", "me*"] {
            assert!(
                name(&format!("/ssh:{user}@gate|ssh:inner:/x")).is_none(),
                "{user}"
            );
            assert!(
                name(&format!("/ssh:gate|ssh:{user}@inner:/x")).is_some(),
                "{user}"
            );
        }
        crate::remote::container::register();
        assert!(
            name("/ssh:h|docker:-x:/x").is_none(),
            "docker would read an option"
        );
        assert!(name("/ssh:h|docker:-u@web:/x").is_none());
        assert!(name("/ssh:h|docker:web:/x").is_some());
    }

    #[test]
    fn the_master_socket_depends_on_the_whole_ssh_route() {
        let vfs = SshVfs::new(SshConfig {
            rt: test_runtime().handle().clone(),
            env: Arc::new(Vec::new),
            control_dir: PathBuf::from("/run/ned"),
            events: Arc::new(|_| {}),
        });
        let control_path = |path: &str, mode: Mode| {
            vfs.connection(&name(path).expect("a remote name"))
                .ssh_args(mode, false)
                .into_iter()
                .map(|arg| arg.into_string().unwrap())
                .find(|arg| arg.starts_with("ControlPath="))
                .expect("a control path")
        };
        let route = "/ssh:a@gate#22|ssh:web:/work";
        let socket = control_path(route, Mode::Open);
        crate::remote::sudo::register();
        assert_eq!(
            control_path("/ssh:a@gate#22|ssh:web|sudo:web:/", Mode::Batch),
            socket
        );
        for mode in [Mode::Batch, Mode::Signal, Mode::Stop] {
            assert_eq!(control_path("/ssh:a@gate#22|ssh:web:/etc", mode), socket);
        }
        for other in [
            "/ssh:a@other#22|ssh:web:/work",
            "/ssh:b@gate#22|ssh:web:/work",
            "/ssh:a@gate#23|ssh:web:/work",
            "/ssh:a@gate#22|ssh:alias:/work",
            "/ssh:web:/work",
        ] {
            assert_ne!(control_path(other, Mode::Open), socket, "{other}");
        }
        assert_ne!(
            control_path("/ssh:web:/", Mode::Open),
            control_path("/ssh:alias:/", Mode::Open)
        );
    }

    #[test]
    fn a_move_where_hard_links_fail_keeps_the_source_at_its_name() {
        if std::process::Command::new("perl").arg("-v").output().is_err() {
            return;
        }
        let dir = scratch("no-links");
        std::fs::write(
            dir.join("RefuseLinks.pm"),
            "package RefuseLinks; BEGIN { *CORE::GLOBAL::link = sub { $! = 1; 0 } } 1;\n",
        )
        .unwrap();
        let helpers = r#"fail() { echo "$1" >&2; return 1; }; ndir() { [ -d "$1" ] && [ ! -L "$1" ]; }; "#;
        let (file, moved) = (dir.join("file"), dir.join("moved"));
        for refuse in [true, false] {
            std::fs::write(&file, "kept").unwrap();
            let mut move_new = std::process::Command::new("/bin/sh");
            move_new
                .arg("-c")
                .arg(format!(r#"{helpers}{BSD_MOVE}ninstall_new "$1" "$2""#))
                .arg("sh")
                .arg(&file)
                .arg(&moved);
            if refuse {
                move_new.env("PERL5LIB", &dir).env("PERL5OPT", "-MRefuseLinks");
            }
            let out = move_new.output().unwrap();
            assert_eq!(
                out.status.success(),
                !refuse,
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let kept = if refuse { &file } else { &moved };
            assert_eq!(std::fs::read(kept).unwrap(), b"kept");
            assert!(!(if refuse { &moved } else { &file }).exists());
            let claims = std::fs::read_dir(&dir)
                .unwrap()
                .filter(|entry| {
                    entry
                        .as_ref()
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".ned-move")
                })
                .count();
            assert_eq!(claims, 0);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn sh(script: &str, args: &[&Path]) -> std::process::Output {
        std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(script)
            .arg("sh")
            .args(args)
            .output()
            .unwrap()
    }

    fn bsd_move_scripts() -> Vec<(AttributeSource, String)> {
        let scripts: Vec<_> = [
            AttributeSource::Find,
            AttributeSource::StatPrintf,
            AttributeSource::StatC,
            AttributeSource::Bsd,
            AttributeSource::Ls,
        ]
        .into_iter()
        .filter(|source| {
            let out = sh(&format!("{}nkind /", source.file_helpers()), &[]);
            out.status.success() && out.stdout == b"d"
        })
        .map(|source| {
            let helpers = format!(
                r#"fail() {{ printf "%s\n" "$1" >&2; exit 1; }}; {LOOKUP}{}{BSD_MOVE}"#,
                source.file_helpers()
            );
            (source, helpers)
        })
        .collect();
        assert!(!scripts.is_empty(), "no attribute source works here");
        scripts
    }

    fn tree(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut entries = Vec::new();
        let mut pending = vec![dir.to_path_buf()];
        while let Some(at) = pending.pop() {
            for entry in std::fs::read_dir(&at).unwrap() {
                let path = entry.unwrap().path();
                let meta = std::fs::symlink_metadata(&path).unwrap();
                let held = if meta.is_symlink() {
                    std::fs::read_link(&path)
                        .unwrap()
                        .into_os_string()
                        .into_encoded_bytes()
                } else if meta.is_dir() {
                    pending.push(path.clone());
                    Vec::new()
                } else {
                    std::fs::read(&path).unwrap()
                };
                entries.push((path, held));
            }
        }
        entries.sort();
        entries
    }

    fn make_entry(src: &Path, kind: &str) {
        match kind {
            "file" => std::fs::write(src, "one\n").unwrap(),
            "link" => std::os::unix::fs::symlink("elsewhere", src).unwrap(),
            _ => {
                std::fs::create_dir_all(src.join("sub")).unwrap();
                std::fs::write(src.join("sub/b.txt"), "two\n").unwrap();
            }
        }
    }

    /// `ndev` simulates a destination on another device.
    #[test]
    fn a_move_across_file_systems_is_refused() {
        if std::process::Command::new("perl").arg("-v").output().is_err() {
            return;
        }
        let dir = scratch("cross-move");
        let (here, away) = (dir.join("here"), dir.join("away"));
        let (src, dst, kept) = (here.join("src"), away.join("dst"), away.join("kept"));
        let elsewhere = r#"away=$3; ndev() { case $1 in "$away"/*) echo 2;; *) echo 1;; esac; }; "#;
        for (attributes, helpers) in bsd_move_scripts() {
            for kind in ["file", "link", "folder"] {
                for replace in [false, true] {
                    if replace && kind != "folder" {
                        continue;
                    }
                    std::fs::create_dir_all(&here).unwrap();
                    std::fs::create_dir_all(&away).unwrap();
                    make_entry(&src, kind);
                    let (call, to) = if replace {
                        std::fs::create_dir(&kept).unwrap();
                        ("nmv", &kept)
                    } else {
                        ("nmove_new", &dst)
                    };
                    let before = (tree(&here), tree(&away));
                    let out = sh(
                        &format!(r#"{helpers}{elsewhere}{call} "$1" "$2""#),
                        &[&src, to, &away],
                    );
                    let said = String::from_utf8_lossy(&out.stderr);
                    assert!(!out.status.success(), "{attributes:?} {kind} {call}");
                    assert_eq!(
                        said.lines().last(),
                        Some(
                            "Cannot move across file systems on this host: copy it, then delete the original"
                        ),
                        "{attributes:?} {kind} {call}: {said}"
                    );
                    assert_eq!(
                        (tree(&here), tree(&away)),
                        before,
                        "{attributes:?} {kind} {call}: nothing changes on either side"
                    );
                    std::fs::remove_dir_all(&here).unwrap();
                    std::fs::remove_dir_all(&away).unwrap();
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn login_shells() -> Vec<&'static str> {
        [
            "/bin/sh",
            "/usr/bin/bash",
            "/usr/bin/zsh",
            "/usr/bin/fish",
            "/usr/bin/dash",
            "/bin/csh",
            "/usr/bin/tcsh",
        ]
        .into_iter()
        .filter(|shell| Path::new(shell).exists())
        .collect()
    }

    #[test]
    fn every_login_shell_hands_the_script_its_arguments_byte_for_byte() {
        let scratch = scratch("shells");
        let args: Vec<OsString> = [
            &b"plain/path.txt"[..],
            b"it's",
            b"a\\b\\\\c",
            b"100% \"done\" $HOME `id` !! ~x",
            b"new\nline\n",
            b"tab\tand \xc3\xa9t\xc3\xa9",
            b"\x01\x7f\xff",
            b"",
            b"-n",
        ]
        .iter()
        .map(|bytes| path_of_bytes(bytes).into_os_string())
        .collect();
        let plain: Vec<OsString> = ["src/main.rs", "a b", "", "-n", "x=$y"]
            .map(OsString::from)
            .into();
        for args in [args, plain] {
            let refs: Vec<&OsStr> = args.iter().map(OsString::as_os_str).collect();
            let line = login_line("printf \"%s\\0\" \"$@\"", &refs);
            for shell in login_shells() {
                let out = std::process::Command::new(shell)
                    .arg("-c")
                    .arg(&line)
                    .env("HOME", &scratch)
                    .env("XDG_CONFIG_HOME", &scratch)
                    .env("XDG_DATA_HOME", &scratch)
                    .output()
                    .expect("the shell runs");
                assert!(
                    out.status.success(),
                    "{shell}: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                let body = after_sentinel(&out.stdout).expect("the sentinel");
                let got: Vec<OsString> = body
                    .split(|&b| b == 0)
                    .take(args.len())
                    .map(|bytes| path_of_bytes(bytes).into_os_string())
                    .collect();
                assert_eq!(got, args, "{shell}: {line}");
            }
        }
        let _ = std::fs::remove_dir_all(&scratch);
    }

    fn test_runtime() -> &'static tokio::runtime::Runtime {
        static RT: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("a runtime")
        });
        &RT
    }

    fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ned-ssh-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        dir
    }

    /// A file stands in for each master. `state/.cut` drops the connection after N input bytes.
    /// `state/.drop` disconnects on matching output but leaves the command running.
    /// `state/.lost-reply` runs the command and a competing writer, then drops all output.
    /// `state/var` stands for `/var/tmp`.
    const FAKE_SSH: &str = r#"#!/bin/sh
batch=no; ctl=
while [ $# -gt 0 ]; do
  case $1 in
    -o) [ "$2" = BatchMode=yes ] && batch=yes; shift 2 ;;
    -O) ctl=$2; shift 2 ;;
    -J|-p|-l) shift 2 ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
host=$1; shift
master=${FAKE_SSH_STATE:?}/${host:?}
if [ -n "$ctl" ]; then echo "$ctl $host" >> "$FAKE_SSH_LOG"; rm -f -- "$master"; exit 0; fi
if [ -e "$master" ]; then echo "mux $host" >> "$FAKE_SSH_LOG"
elif [ $batch = yes ]; then
  echo "refused $host" >> "$FAKE_SSH_LOG"; echo "Permission denied (publickey,password)." >&2; exit 255
else
  if [ -e "$FAKE_SSH_STATE/.password" ]; then
    pw=$("$SSH_ASKPASS" "$host's password: " </dev/null) || exit 255
    [ "$pw" = "$(cat "$FAKE_SSH_STATE/.password")" ] ||
      { echo "Permission denied, please try again." >&2; exit 255; }
  fi
  echo "open $host" >> "$FAKE_SSH_LOG"; : > "$master"
fi
if [ -f "$master.connection" ]; then SSH_CONNECTION=$(cat "$master.connection"); export SSH_CONNECTION; fi
echo "Welcome to $host"
line=$(printf '%s' "$1" | sed "s|/var/tmp/ned-save|$FAKE_SSH_STATE/var/ned-save|g")
if [ -e "$FAKE_SSH_STATE/.lost-reply" ]; then
  /bin/sh -c "$line" >/dev/null || exit 1
  mv "$FAKE_SSH_STATE/.lost-reply" "$HOME/notes" || exit 1
  echo "Connection to $host closed by remote host." >&2; exit 255
fi
if [ -e "$FAKE_SSH_STATE/.cut" ]; then
  head -c "$(cat "$FAKE_SSH_STATE/.cut")" | /bin/sh -c "$line"
  echo "Connection to $host closed by remote host." >&2; exit 255
fi
if [ -e "$FAKE_SSH_STATE/.drop" ]; then
  out=$FAKE_SSH_STATE/out
  exec 3<&0
  { /bin/sh -c "$line" <&3 > "$out" 2>&1; echo $? > "$out.rc"; } &
  i=0
  while [ $i -lt 500 ] && ! grep -q -a -f "$FAKE_SSH_STATE/.drop" "$out" 2>/dev/null; do
    i=$((i+1)); sleep 0.02
  done
  cat "$out"; echo "Connection to $host closed by remote host." >&2; exit 255
fi
exec /bin/sh -c "$line"
"#;

    struct Fake {
        dir: PathBuf,
        vfs: SshVfs,
        events: Arc<Mutex<Vec<ConnectionEvent>>>,
    }

    fn write_tool(bin: &Path, name: &str, script: &str) {
        // Open the executable for writing in a child. A concurrent fork in the test process
        // could otherwise inherit the writer and cause ETXTBSY when the program starts.
        let path = bin.join(name);
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", r#"printf '%s' "$2" > "$1""#, "sh"])
            .arg(&path)
            .arg(script)
            .status()
            .expect("start the script writer");
        assert!(status.success(), "write {}: {status}", path.display());
        crate::test_tools::set_mode(&path, 0o755).expect("executable");
    }

    impl Fake {
        fn new(label: &str) -> Fake {
            let dir = crate::path::canonical(&scratch(label)).unwrap();
            let bin = dir.join("bin");
            for sub in ["bin", "state/var", "home"] {
                std::fs::create_dir_all(dir.join(sub)).expect("a directory");
            }
            write_tool(&bin, "ssh", FAKE_SSH);
            let env: Vec<(OsString, OsString)> = [
                ("PATH", format!("{}:/usr/bin:/bin", bin.display())),
                ("SSH_ASKPASS", bin.join("askpass").display().to_string()),
                ("TMPDIR", dir.join("home").display().to_string()),
                ("LS_BLOCK_SIZE", "1K".to_owned()),
                ("HOME", dir.join("home").display().to_string()),
                ("XDG_DATA_HOME", dir.join("data").display().to_string()),
                ("FAKE_SSH_LOG", dir.join("log").display().to_string()),
                ("FAKE_SSH_STATE", dir.join("state").display().to_string()),
            ]
            .into_iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v)))
            .collect();
            let events = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&events);
            let new_home = dir.join("state/home");
            let vfs = SshVfs::new(SshConfig {
                rt: test_runtime().handle().clone(),
                env: Arc::new(move || {
                    let mut env = env.clone();
                    if let Ok(home) = std::fs::read_to_string(&new_home) {
                        env.iter_mut().find(|(key, _)| key == "HOME").unwrap().1 = home.into();
                    }
                    env
                }),
                control_dir: dir.join("sockets"),
                events: Arc::new(move |event| sink.lock().push(event)),
            });
            Fake { dir, vfs, events }
        }

        fn name(&self, local: &str) -> PathBuf {
            PathBuf::from(format!("/ssh:testhost:{}", self.dir.join(local).display()))
        }

        fn change_home(&self) -> PathBuf {
            let next = self.dir.join("new home");
            std::fs::create_dir(&next).unwrap();
            std::fs::write(self.dir.join("state/home"), next.as_os_str().as_encoded_bytes()).unwrap();
            next
        }

        fn routed(&self) -> Routed {
            let pool = ned_base::CpuPool::new(ned_base::PoolConfig {
                cpu_permits: 1,
                io_workers: 1,
            });
            Routed::new(
                Arc::new(crate::fs::LocalVfs::new(pool)),
                Arc::new(SshVfs::new((*self.vfs.shared.config).clone())),
            )
        }

        fn log(&self) -> String {
            std::fs::read_to_string(self.dir.join("log")).unwrap_or_default()
        }

        fn run<T>(&self, f: impl Future<Output = T>) -> T {
            test_runtime().block_on(f)
        }

        fn kinds(&self) -> Vec<ConnectionEventKind> {
            self.events.lock().iter().map(|e| e.kind.clone()).collect()
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).expect("metadata").permissions().mode() & 0o7777
    }

    #[test]
    fn reading_a_file_never_runs_a_jumps_name() {
        // Older OpenSSH clients pass jump names to a shell.
        const OLD_SSH: &str = "#!/bin/sh\nwhile [ $# -gt 0 ]; do\n  [ \"$1\" = -J ] && /bin/sh -c \"true $2\"\n  shift\ndone\nexit 255\n";
        let fake = Fake::new("jump-names");
        write_tool(&fake.dir.join("bin"), "ssh", OLD_SSH);
        let routed = fake.routed();
        let ran = fake.dir.join("ran");
        for path in [
            format!("/ssh:[$(touch${{IFS}}{})]|ssh:h:/x.png", ran.display()),
            format!("/ssh:[`touch${{IFS}}{}`]|ssh:h:/x.png", ran.display()),
            format!("/ssh:[x;touch${{IFS}}{}]|ssh:h:/x.png", ran.display()),
            format!("/ssh:gate|ssh:[$(touch${{IFS}}{})]|ssh:h:/x.png", ran.display()),
            format!("/ssh:[$(touch${{IFS}}{})]@gate|ssh:h:/x.png", ran.display()),
        ] {
            let path = Path::new(&path);
            fake.run(routed.read(path)).expect_err("no such file");
            fake.run(routed.stat(path)).expect_err("no such file");
            assert!(!ran.exists(), "{} ran a command", path.display());
        }
        assert_eq!(fake.kinds(), [], "no connection was opened");
    }

    #[test]
    fn uutils_metadata_opens_the_host_and_lists_its_home() {
        const FIXTURE: &str = include_str!("../../../../../tests/data/proc/remote/uutils.sh");
        for source in [
            AttributeSource::Find,
            AttributeSource::StatPrintf,
            AttributeSource::StatC,
        ] {
            let fake = Fake::new("file-tools");
            let bin = fake.dir.join("bin");
            let unsupported = "#!/bin/sh\necho 'find: unknown predicate -printf' >&2\nexit 1\n";
            write_tool(
                &bin,
                "find",
                if source == AttributeSource::Find {
                    FIXTURE
                } else {
                    unsupported
                },
            );
            let stat = if source == AttributeSource::StatC {
                format!("#!/bin/sh\nfor arg do [ \"$arg\" != --printf ] || exit 1; done\n{FIXTURE}")
            } else {
                FIXTURE.to_owned()
            };
            write_tool(&bin, "stat", &stat);
            write_tool(&bin, "ls", FIXTURE);
            std::fs::write(fake.dir.join("home/a.txt"), "one\n").expect("the file");
            let home = Path::new("/ssh:testhost:~/");
            let entries = fake.run(fake.vfs.list_dir(home)).expect("first listing");
            let conn = fake.vfs.connection(&RemoteName::parse(home).unwrap());
            assert_eq!(conn.probe().unwrap().attributes, source);
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].name, "a.txt");
            let attr = fake
                .run(fake.vfs.stat(&home.join("a.txt")))
                .expect("file attributes");
            assert_eq!(entries[0].stat, attr);
            if source != AttributeSource::Find {
                let operands = [fake.dir.join("home/missing"), fake.dir.join("home/a.txt")];
                let (_, batch) = fake.run(conn.stat_paths(|_| operands.to_vec())).unwrap();
                assert_eq!(batch[0].as_ref().unwrap_err().kind(), io::ErrorKind::NotFound);
                assert_eq!(batch[1].as_ref().unwrap(), &attr);
            }
            assert_eq!((attr.mode, attr.nlink, attr.len), (0o644, 2, 4));
            assert_eq!(
                attr.mtime,
                Some(
                    UNIX_EPOCH
                        + Duration::new(
                            1_761_974_605,
                            if source == AttributeSource::StatC {
                                0
                            } else {
                                125_000_000
                            }
                        )
                )
            );
        }
    }

    #[test]
    fn posix_rows_keep_names_and_link_targets_separate_from_the_columns() {
        let fake = Fake::new("posix-attributes");
        let bin = fake.dir.join("bin");
        for tool in ["find", "stat"] {
            write_tool(&bin, tool, "#!/bin/sh\nexit 1\n");
        }
        write_tool(
            &bin,
            "ls",
            r#"#!/bin/sh
# POSIX long dates in the C locale, with no TIME_STYLE extension.
follow=no
for p do [ "$p" = -L ] && follow=yes; done
case "$p" in
  /) echo 'drwxr-xr-x 3 0 0 4096 Oct 10  2020 /';;
  *link) if [ "$follow" = no ]; then
    printf 'lrwxrwxrwx 1 501 20 8 Oct 10  2020 %s -> a -> b\n\n\n' "$p"; exit 0
  fi; printf '%s\n' "-rwsr-xr-x 2 501 20 4 Oct 10  2020 $p";;
  *) printf '%s\n' "-rwsr-xr-x 2 501 20 4 Oct 10  2020 $p";;
esac
"#,
        );
        let name = "a -> b\n\n";
        std::fs::write(fake.dir.join("home").join(name), "abc\n").unwrap();
        std::os::unix::fs::symlink(name, fake.dir.join("home/link")).unwrap();
        let home = Path::new("/ssh:testhost:~/");
        let entries = fake.run(fake.vfs.list_dir(home)).unwrap();
        assert_eq!(
            fake.vfs
                .connection(&RemoteName::parse(home).unwrap())
                .probe()
                .unwrap()
                .attributes,
            AttributeSource::Ls
        );
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, name);
        let stat = &entries[0].stat;
        assert_eq!(
            (
                stat.mode,
                stat.nlink,
                stat.owner.uid(),
                stat.owner.gid(),
                stat.len
            ),
            (0o4755, 2, Some(501), Some(20), 4)
        );
        assert_eq!(stat.mtime, Some(UNIX_EPOCH + Duration::from_secs(1_602_288_000)));
        assert_eq!(entries[1].link_target.as_deref(), Some(Path::new(name)));
        assert_eq!(fake.run(fake.vfs.stat(&home.join("link"))).unwrap(), *stat);
    }

    #[test]
    fn extracting_over_a_remote_link_replaces_only_the_link() {
        let fake = Fake::new("extract-link");
        std::fs::write(fake.dir.join("outside"), b"keep").unwrap();
        let link = fake.dir.join("home/report");
        std::os::unix::fs::symlink("../outside", &link).unwrap();
        let path = fake.name("home/report");
        let err = fake
            .run(
                fake.vfs
                    .write_exclusive_buffered(&path, Bytes::from_static(b"new"), 0o644),
            )
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert!(link.is_symlink());
        fake.run(fake.vfs.write_new(&path, Bytes::from_static(b"new"), 0o644))
            .unwrap();
        assert_eq!(std::fs::read(fake.dir.join("outside")).unwrap(), b"keep");
        assert!(!link.is_symlink());
        assert_eq!(std::fs::read(link).unwrap(), b"new");
    }

    #[test]
    fn exclusive_saves_use_the_hosts_mask_and_keep_an_existing_file() {
        let fake = Fake::new("exclusive-save");
        for (mask, expected) in [("077", 0o600), ("022", 0o644)] {
            let ssh = FAKE_SSH.replacen("#!/bin/sh\n", &format!("#!/bin/sh\numask {mask}\n"), 1);
            write_tool(&fake.dir.join("bin"), "ssh", &ssh);
            let path = fake.name(mask);
            fake.run(
                fake.vfs
                    .write_exclusive(&path, Bytes::from_static(b"first"), None),
            )
            .unwrap();
            assert_eq!(mode_of(&fake.dir.join(mask)), expected);
            let err = fake
                .run(
                    fake.vfs
                        .write_exclusive(&path, Bytes::from_static(b"second"), None),
                )
                .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(std::fs::read(fake.dir.join(mask)).unwrap(), b"first");
        }
    }

    #[test]
    fn new_copies_respect_both_source_permissions_and_the_hosts_mask() {
        let fake = Fake::new("copy-mode");
        for (mask, source, expected) in [
            ("022", 0o600, 0o600),
            ("077", 0o644, 0o600),
            ("022", 0o770, 0o640),
        ] {
            let ssh = FAKE_SSH.replacen("#!/bin/sh\n", &format!("#!/bin/sh\numask {mask}\n"), 1);
            write_tool(&fake.dir.join("bin"), "ssh", &ssh);

            let name = format!("copy-{mask}-{source:o}");
            let request = SaveRequest {
                new_file_most: Some(source),
                ..SaveRequest::default()
            };
            let saved = fake
                .run(
                    fake.vfs
                        .save(&fake.name(&name), Bytes::from_static(b"new"), &request),
                )
                .unwrap();
            assert_eq!(mode_of(&fake.dir.join(&name)), expected, "{name}");
            assert_eq!(saved.stat.mode, expected, "{name}");
        }
    }

    #[test]
    fn a_darwin_host_saves_through_a_link_with_its_installed_mv_and_byte_sized_ls() {
        let fake = Fake::new("posix-save");
        let bin = fake.dir.join("bin");
        for tool in ["find", "stat"] {
            write_tool(&bin, tool, "#!/bin/sh\nexit 1\n");
        }
        write_tool(&bin, "uname", "#!/bin/sh\necho Darwin\n");
        // BSD getopt stops at the mode. Every subsequent operand is a filename.
        write_tool(
            &bin,
            "chmod",
            r#"#!/bin/sh
while getopts "" opt; do exit 1; done
shift "$((OPTIND - 1))"
[ "$#" = 2 ] || { echo "chmod: $2: No such file or directory" >&2; exit 1; }
PATH=/usr/bin:/bin exec chmod -- "$@"
"#,
        );
        let filename = "name with spaces\n";
        let path = fake.dir.join(filename);
        std::fs::write(&path, b"old").unwrap();
        set_mode(&path, 0o754);
        std::os::unix::fs::symlink(filename, fake.dir.join("link")).unwrap();
        let link = fake.name("link");
        let saved = fake
            .run(fake.vfs.save(
                &link,
                Bytes::from_static(b"new contents"),
                &SaveRequest::default(),
            ))
            .unwrap();
        assert!(fake.dir.join("link").is_symlink());
        assert_eq!(std::fs::read(&path).unwrap(), b"new contents");
        assert!(!fake.dir.join("name with spaces").exists());
        assert_eq!((saved.stat.mode, saved.stat.len), (0o754, 12));
        assert_eq!(saved.stat, fake.run(fake.vfs.stat(&link)).unwrap());
        for (file, mode) in [("default", None), ("private", Some(0o600))] {
            let meta = SaveRequest {
                new_file_mode: mode,
                ..SaveRequest::default()
            };
            let saved = fake
                .run(fake.vfs.save(&fake.name(file), Bytes::from_static(b"new"), &meta))
                .unwrap();
            assert_eq!(saved.stat.mode, mode_of(&fake.dir.join(file)));
            if let Some(mode) = mode {
                assert_eq!(saved.stat.mode, mode);
            }
        }
    }

    #[test]
    fn a_failed_lookup_keeps_the_link_and_the_private_file_on_save_or_copy() {
        let fake = Fake::new("save-lookup-error");
        let bin = fake.dir.join("bin");
        for tool in ["find", "stat"] {
            write_tool(&bin, tool, "#!/bin/sh\nexit 1\n");
        }
        write_tool(
            &bin,
            "ls",
            r#"#!/bin/sh
for p do :; done
case "$p" in
  */link|*/private) echo "ls: $p: Input/output error" >&2; exit 1;;
esac
PATH=/usr/bin:/bin exec ls "$@"
"#,
        );
        let private = fake.dir.join("home/private");
        std::fs::write(&private, b"secret").unwrap();
        set_mode(&private, 0o600);
        std::os::unix::fs::symlink("private", fake.dir.join("home/link")).unwrap();
        let check_private = || {
            assert_eq!(mode_of(&private), 0o600);
            assert_eq!(std::fs::read(&private).unwrap(), b"secret");
        };
        for (name, new_file_mode) in [("home/link", None), ("home/private", Some(0o644))] {
            let request = SaveRequest {
                new_file_mode,
                ..SaveRequest::default()
            };
            let result = fake.run(
                fake.vfs
                    .save(&fake.name(name), Bytes::from_static(b"new"), &request),
            );
            assert!(result.is_err(), "{name}");
            assert_eq!(
                std::fs::read_link(fake.dir.join("home/link")).unwrap(),
                Path::new("private")
            );
            check_private();
        }
        std::fs::write(fake.dir.join("source"), b"new").unwrap();
        for overwrite in [false, true] {
            let opts = CopyOpts {
                overwrite,
                ..CopyOpts::default()
            };
            let result = fake.run(
                fake.vfs
                    .copy(&fake.name("source"), &fake.name("home/private"), opts),
            );
            assert!(result.is_err(), "overwrite {overwrite}");
            check_private();
        }
    }

    #[test]
    fn a_copy_without_overwrite_keeps_a_destination_created_during_the_copy() {
        let fake = Fake::new("copy-conflict");
        std::fs::write(fake.dir.join("source"), b"new").unwrap();
        write_tool(
            &fake.dir.join("bin"),
            "cp",
            r#"#!/bin/sh
for p do :; done
if [ -n "$p" ]; then printf original > "$HOME/dest"; fi
PATH=/usr/bin:/bin exec cp "$@"
"#,
        );
        // Exercise the real move, varying only the status it reports for a skipped file.
        for status in [0, 1] {
            write_tool(
                &fake.dir.join("bin"),
                "mv",
                &format!(
                    r#"#!/bin/sh
PATH=/usr/bin:/bin mv "$@"
rc=$?
if [ "$1" = -nT ] && [ -e "$3" ] && [ -e "$4" ]; then exit {status}; fi
exit "$rc"
"#,
                ),
            );
            let result = fake.run(fake.vfs.copy(
                &fake.name("source"),
                &fake.name("home/dest"),
                CopyOpts::default(),
            ));
            let dest = fake.dir.join("home/dest");
            assert_eq!(std::fs::read(&dest).unwrap(), b"original");
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(std::fs::read_dir(fake.dir.join("home")).unwrap().count(), 1);
            std::fs::remove_file(dest).unwrap();
        }
    }

    #[test]
    fn a_save_never_invokes_an_unknown_sync_even_to_probe_it() {
        let fake = Fake::new("busybox-sync");
        let bin = fake.dir.join("bin");
        write_tool(&bin, "uname", "#!/bin/sh\necho Linux\n");
        write_tool(&bin, "perl", "#!/bin/sh\nexit 1\n");
        // Minimal BusyBox sync ignores every argument and syncs the whole host.
        write_tool(&bin, "sync", "#!/bin/sh\necho synced >> \"$FAKE_SSH_LOG\"\n");
        fake.run(fake.vfs.save(
            &fake.name("file"),
            Bytes::from_static(b"new"),
            &SaveRequest::default(),
        ))
        .unwrap();
        fake.run(fake.vfs.sync_parent(&fake.name("file"))).unwrap_err();
        assert!(!fake.log().contains("synced"), "{}", fake.log());
        assert_eq!(std::fs::read(fake.dir.join("file")).unwrap(), b"new");
    }

    #[test]
    fn a_failed_file_sync_prevents_replacement_and_a_failed_directory_sync_fails_no_save() {
        let fake = Fake::new("sync-error");
        let bin = fake.dir.join("bin");
        write_tool(&bin, "uname", "#!/bin/sh\necho Linux\n");
        write_tool(
            &bin,
            "perl",
            r#"#!/bin/sh
for p do :; done
if [ -f "$p" ] && [ -f "$FAKE_SSH_STATE/fail-file" ]; then echo "file sync failed" >&2; exit 1; fi
if [ -d "$p" ]; then echo "directory sync failed" >&2; exit 1; fi
exit 0
"#,
        );
        let path = fake.dir.join("home/file");
        std::fs::write(&path, b"old").unwrap();
        let fail_file = fake.dir.join("state/fail-file");
        std::fs::write(&fail_file, b"").unwrap();
        let save = || {
            fake.run(fake.vfs.save(
                &fake.name("home/file"),
                Bytes::from_static(b"new"),
                &SaveRequest::default(),
            ))
        };
        save().unwrap_err();
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(fake.dir.join("home")).unwrap().count(), 1);
        std::fs::remove_file(fail_file).unwrap();
        save().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
    }

    #[test]
    fn reconnect_uses_the_new_source_even_for_the_operation_that_lost_the_master() {
        let fake = Fake::new("source-reconnect");
        let file = fake.name("home/file");
        std::fs::write(fake.dir.join("home/file"), "four").unwrap();
        set_mode(&fake.dir.join("home/file"), 0o705);
        let conn = fake.vfs.connection(&RemoteName::parse(&file).unwrap());
        let first = fake.run(fake.vfs.stat(&file)).unwrap();
        let probe = conn.probe().unwrap();
        assert_ne!(probe.attributes, AttributeSource::Ls);
        for tool in ["find", "stat"] {
            write_tool(&fake.dir.join("bin"), tool, "#!/bin/sh\nexit 1\n");
        }
        std::fs::remove_file(fake.dir.join("state/testhost")).unwrap();
        let next = fake.run(fake.vfs.stat(&file)).unwrap();
        assert_eq!(conn.probe().unwrap().attributes, AttributeSource::Ls);
        assert_eq!(
            (next.mode, next.len, next.owner),
            (first.mode, first.len, first.owner)
        );
        assert_eq!(
            fake.log()
                .lines()
                .filter(|line| line.starts_with("open "))
                .count(),
            2
        );
        assert!(fake.run(fake.vfs.writable(&file)).unwrap());
        let before = mode_of(&fake.dir.join("home/file"));
        let saved = fake
            .run(
                fake.vfs
                    .save(&file, Bytes::from_static(b"saved"), &SaveRequest::default()),
            )
            .unwrap();
        assert_eq!((saved.stat.mode, saved.stat.len), (before, 5));
        assert_eq!(fake.run(fake.vfs.read(&file)).unwrap(), "saved");
        assert_eq!(fake.run(fake.vfs.stat(&file)).unwrap(), saved.stat);
    }

    #[test]
    fn a_batch_checks_file_contents_in_one_host_call() {
        let fake = Fake::new("sums");
        std::fs::write(fake.dir.join("first\nfile"), b"abc").unwrap();
        std::fs::write(fake.dir.join("other"), b"").unwrap();
        fake.run(fake.vfs.stat(&fake.name("other"))).unwrap();
        let before = fake.log().lines().count();
        let names = ["first\nfile", "other", "first\nfile"]
            .iter()
            .map(|path| RemoteName::operand(&fake.name(path)).unwrap())
            .collect();
        let sums = fake.run(fake.vfs.sha256_many(names)).unwrap();
        assert_eq!(
            sums[0],
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_ne!(sums[0], sums[1]);
        assert_eq!(sums[0], sums[2]);
        assert_eq!(fake.log().lines().count() - before, 1);
    }

    #[test]
    fn checking_extraction_targets_batches_links_and_preserves_lookup_errors() {
        let fake = Fake::new("extraction-targets");
        std::fs::create_dir_all(fake.dir.join("closed/inner")).unwrap();
        std::os::unix::fs::symlink("missing", fake.dir.join("dangling")).unwrap();
        fake.run(fake.vfs.stat(&fake.name("closed"))).unwrap();
        set_mode(&fake.dir.join("closed"), 0o000);
        let before = fake.log().lines().count();
        let paths = ["dangling", "missing", "closed/inner"]
            .into_iter()
            .cycle()
            .take(300)
            .map(|name| fake.name(name))
            .collect();
        let results = fake.run(fake.vfs.lstat_many_checked(paths)).unwrap();
        set_mode(&fake.dir.join("closed"), 0o755);
        assert_eq!(results.len(), 300);
        for [link, missing, denied] in results.as_chunks::<3>().0 {
            assert_eq!(link.as_ref().unwrap().kind, FileKind::Symlink);
            assert_eq!(missing.as_ref().unwrap_err().kind(), io::ErrorKind::NotFound);
            assert_eq!(
                denied.as_ref().unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
        }
        let runs = fake.log().lines().count() - before;
        assert!((1..=2).contains(&runs), "{runs} host runs");
    }

    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("a mode");
    }

    #[test]
    fn a_save_with_a_lost_reply_never_runs_again_over_a_later_write() {
        let fake = Fake::new("lost-save-reply");
        let path = fake.dir.join("home/notes");
        std::fs::write(&path, "old").unwrap();
        let name = fake.name("home/notes");
        fake.run(fake.vfs.stat(&name)).unwrap();
        std::fs::write(fake.dir.join("state/.lost-reply"), "theirs").unwrap();
        let before = fake.log().lines().count();
        let err = fake.save(&name, "mine", &SaveRequest::default()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotConnected, "{err}");
        assert!(err.to_string().contains("save may have finished"), "{err}");
        assert_eq!(fake.log().lines().count() - before, 1);
        assert_eq!(std::fs::read(&path).unwrap(), b"theirs");
    }

    #[test]
    fn a_remove_with_a_lost_reply_keeps_a_file_recreated_at_the_same_name() {
        let fake = Fake::new("lost-remove-reply");
        let path = fake.dir.join("home/notes");
        std::fs::write(&path, "old").unwrap();
        let name = fake.name("home/notes");
        fake.run(fake.vfs.stat(&name)).unwrap();
        std::fs::write(fake.dir.join("state/.lost-reply"), "new").unwrap();
        let err = fake.run(fake.vfs.remove_file(&name)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotConnected, "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
    }

    #[test]
    fn a_save_refused_before_starting_can_reconnect() {
        let fake = Fake::new("refused-save");
        let session = fake.dir.join("state/testhost.connection");
        std::fs::write(&session, "127.0.0.1 50000 127.0.0.1 22").unwrap();
        let name = fake.name("home/notes");
        fake.run(fake.vfs.stat(&fake.name("home"))).unwrap();
        std::fs::write(&session, "127.0.0.1 50001 127.0.0.1 22").unwrap();
        fake.save(&name, "new", &expecting(Expect::Absent)).unwrap();
        assert_eq!(std::fs::read(fake.dir.join("home/notes")).unwrap(), b"new");
    }

    #[test]
    fn a_save_the_connection_cuts_short_leaves_the_file_as_it_was() {
        let fake = Fake::new("cut");
        let file = fake.dir.join("a.txt");
        let old = "line one\nline two\nline three\n";
        std::fs::write(&file, old).expect("a file");
        let vfs: &dyn Vfs = &fake.vfs;
        let a = fake.name("a.txt");
        fake.run(vfs.stat(&a)).expect("opened");
        std::fs::write(fake.dir.join("state/.cut"), "5").expect("the cut");
        let before = fake.log().lines().count();
        let text = Bytes::from(old.repeat(4));
        let err = fake
            .run(vfs.save(&a, text, &SaveRequest::default()))
            .expect_err("a save cut short fails");
        assert_eq!(err.kind(), io::ErrorKind::NotConnected, "{err}");
        assert_eq!(std::fs::read_to_string(&file).expect("the file"), old);
        let left: Vec<_> = std::fs::read_dir(&fake.dir)
            .expect("listed")
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp.ned."))
            .collect();
        assert!(left.is_empty(), "no temporary file stays: {left:?}");
        let runs = fake.log().lines().count() - before;
        assert_eq!(runs, 1, "a run the host started is never run again");
    }

    /// BusyBox `stat` lacks `--printf` and reports whole seconds.
    const SOURCES: [(&str, &[&str]); 4] = [
        ("find", &[]),
        ("stat", &["find"]),
        ("busybox", &["find", "stat --printf"]),
        ("ls", &["find", "stat"]),
    ];

    impl Fake {
        fn without(label: &str, tools: &[&str]) -> Fake {
            let fake = Fake::new(label);
            for tool in tools {
                let (tool, script) = match tool.split_once(' ') {
                    Some((tool, option)) => (
                        tool,
                        format!(
                            "#!/bin/sh\ncase \"$*\" in *{option}*) exit 1;; esac\n\
                             PATH=/usr/bin:/bin exec {tool} \"$@\"\n"
                        ),
                    ),
                    None => (*tool, "#!/bin/sh\nexit 1\n".to_owned()),
                };
                write_tool(&fake.dir.join("bin"), tool, &script);
            }
            fake
        }

        fn with_posix_ls(label: &str) -> Fake {
            let fake = Fake::without(label, &["find", "stat"]);
            write_tool(
                &fake.dir.join("bin"),
                "ls",
                "#!/bin/sh\nunset TIME_STYLE\nPATH=/usr/bin:/bin\nexec ls \"$@\"\n",
            );
            fake
        }

        fn save(&self, name: &Path, text: &'static str, request: &SaveRequest) -> io::Result<SavedFile> {
            self.run(self.vfs.save(name, Bytes::from_static(text.as_bytes()), request))
        }

        fn expect_file(&self, name: &Path, stat: &Stat) -> SaveRequest {
            let mut request = expecting(Expect::of(Some(stat)));
            if !stat.tells_apart() {
                let old = self.run(self.vfs.read(name)).unwrap();
                request.expected_hash = Some(xxhash_rust::xxh3::xxh3_128(&old));
            }
            request
        }

        fn copies(&self) -> Vec<PathBuf> {
            let Ok(user) = std::fs::read_dir(self.dir.join("state/var")) else {
                return Vec::new();
            };
            user.flatten()
                .flat_map(|dir| std::fs::read_dir(dir.path()).into_iter().flatten().flatten())
                .map(|entry| entry.path())
                .collect()
        }

        fn stages(&self, dir: &str) -> Vec<OsString> {
            std::fs::read_dir(self.dir.join(dir))
                .unwrap()
                .flatten()
                .map(|entry| entry.file_name())
                .filter(|name| name.to_string_lossy().contains(".tmp.ned."))
                .collect()
        }
    }

    fn expecting(expect: Expect) -> SaveRequest {
        SaveRequest {
            expect,
            create_parents: true,
            ..SaveRequest::default()
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_busy_host_file_must_be_the_same_file_and_a_mount() {
        let fake = Fake::new("save-mount");
        let bin = fake.dir.join("bin");
        write_tool(
            &bin,
            "mv",
            r#"#!/bin/sh
PATH=/usr/bin:/bin
for p do :; done
if [ "$p" = ./notes ]; then
  if [ -f "$HOME/other" ]; then mv -f "$HOME/other" "$p"; fi
  echo "mv: Device or resource busy" >&2
  exit 1
fi
exec mv "$@"
"#,
        );
        let name = fake.name("home/notes");
        let path = fake.dir.join("home/notes");
        std::fs::write(&path, "old").unwrap();
        let stat = fake.run(fake.vfs.stat(&name)).unwrap();
        let request = SaveRequest {
            replace_protected: true,
            ..expecting(Expect::of(Some(&stat)))
        };
        let err = fake.save(&name, "ours", &request).unwrap_err();
        assert!(err.to_string().contains("resource busy"), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), b"old");

        // Give only the target a different mount ID to simulate a file mount.
        write_tool(
            &bin,
            "sed",
            r#"#!/bin/sh
PATH=/usr/bin:/bin
if [ "$3" = /proc/self/fdinfo/3 ] && [ "$HOME/notes" -ef /proc/self/fd/3 ]; then echo 9999999; exit 0; fi
exec sed "$@"
"#,
        );
        let saved = fake.save(&name, "ours", &request).unwrap();
        assert_eq!(saved.how, How::InPlace);
        assert_eq!(saved.stat.id, stat.id);
        assert_eq!(std::fs::read(&path).unwrap(), b"ours");
        std::fs::write(fake.dir.join("home/other"), "theirs").unwrap();
        let request = SaveRequest {
            expect: Expect::of(Some(&saved.stat)),
            ..request
        };
        let err = fake.save(&name, "next", &request).unwrap_err();
        assert!(super::super::not_as_expected(&err), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), b"theirs");
        assert!(fake.stages("home").is_empty());
        assert!(fake.copies().is_empty());
    }

    #[test]
    fn a_host_with_only_a_rounded_time_needs_the_contents_the_writer_read() {
        for fake in [
            Fake::with_posix_ls("save-coarse"),
            Fake::without("save-seconds", &["find", "stat"]),
        ] {
            let path = fake.dir.join("home/notes");
            let name = fake.name("home/notes");
            let time = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
            let write = |text| {
                std::fs::write(&path, text).unwrap();
                super::super::ops::set_file_time(&path, time).unwrap();
            };
            write("first");
            let stat = fake.run(fake.vfs.stat(&name)).unwrap();
            assert!(!stat.tells_apart());
            let first = fake.expect_file(&name, &stat);

            write("later");
            assert_eq!(fake.run(fake.vfs.stat(&name)).unwrap(), stat);
            for request in [expecting(Expect::of(Some(&stat))), first] {
                let err = fake.save(&name, "mine", &request).unwrap_err();
                assert!(err.get_ref().is_some_and(|e| e.is::<ChangedOnDisk>()), "{err}");
                assert_eq!(std::fs::read(&path).unwrap(), b"later");
            }

            let later = fake.expect_file(&name, &stat);
            fake.save(&name, "mine", &later).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), b"mine");
            assert!(fake.stages("home").is_empty());
        }
    }

    #[test]
    fn a_host_compares_the_bytes_after_the_transfer() {
        let fake = Fake::new("save-transferring");
        let path = fake.dir.join("home/notes");
        std::fs::write(&path, "first").unwrap();
        let name = Path::new("/ssh:testhost:notes");
        let stat = fake.run(fake.vfs.stat(name)).unwrap();
        write_tool(
            &fake.dir.join("bin"),
            "cat",
            "#!/bin/sh\nPATH=/usr/bin:/bin\ncat \"$@\" || exit 1\n[ $# -eq 0 ] || exit 0\n\
             touch -r \"$HOME/notes\" \"$HOME/time\"; printf other > \"$HOME/notes\"; touch -r \"$HOME/time\" \"$HOME/notes\"\n",
        );
        let request = SaveRequest {
            expected_hash: Some(xxhash_rust::xxh3::xxh3_128(b"first")),
            ..expecting(Expect::of(Some(&stat)))
        };
        let err = fake.save(name, "mine", &request).unwrap_err();
        assert!(super::super::not_as_expected(&err), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), b"other");
        assert!(fake.stages("home").is_empty());
    }

    #[test]
    fn an_entry_save_on_a_host_rejects_a_substituted_link() {
        let fake = Fake::new("save-entry");
        let home = fake.dir.join("home");
        let name = Path::new("/ssh:testhost:notes");
        std::fs::write(home.join("notes"), b"first").unwrap();
        let stat = fake.run(fake.vfs.lstat(name)).unwrap();
        let mut request = SaveRequest {
            no_follow: true,
            expected_hash: Some(xxhash_rust::xxh3::xxh3_128(b"first")),
            ..expecting(Expect::of(Some(&stat)))
        };
        std::fs::rename(home.join("notes"), home.join("old")).unwrap();
        std::os::unix::fs::symlink("old", home.join("notes")).unwrap();
        let err = fake.save(name, "patch", &request).unwrap_err();
        assert!(super::super::not_as_expected(&err), "{err}");
        assert_eq!(std::fs::read(home.join("old")).unwrap(), b"first");
        std::fs::remove_file(home.join("old")).unwrap();
        request.expect = Expect::Absent;
        request.expected_hash = None;
        assert!(fake.save(name, "patch", &request).is_err());
        assert!(!home.join("old").exists());
    }

    #[test]
    fn a_host_without_perl_cannot_follow_a_link_at_the_in_place_open() {
        let fake = Fake::without("in-place-entry", &["perl"]);
        let home = fake.dir.join("home");
        std::fs::write(home.join("notes"), b"first").unwrap();
        std::fs::hard_link(home.join("notes"), home.join("other")).unwrap();
        write_tool(
            &fake.dir.join("bin"),
            "dd",
            "#!/bin/sh\nPATH=/usr/bin:/bin\ncase \"$*\" in *of=./notes*) \
             mv notes old && ln -s old notes || exit 1;; esac\nexec dd \"$@\"\n",
        );
        let name = Path::new("/ssh:testhost:notes");
        let stat = fake.run(fake.vfs.lstat(name)).unwrap();
        let request = SaveRequest {
            no_follow: true,
            expected_hash: Some(xxhash_rust::xxh3::xxh3_128(b"first")),
            ..expecting(Expect::of(Some(&stat)))
        };
        assert!(fake.save(name, "patch", &request).is_err());
        assert!(home.join("notes").is_symlink());
        assert_eq!(std::fs::read(home.join("other")).unwrap(), b"first");
    }

    #[test]
    fn a_dangling_link_on_a_host_gets_its_file_there() {
        for (label, missing) in SOURCES {
            let fake = Fake::without(&format!("dangling-{label}"), missing);
            let home = fake.dir.join("home");
            std::os::unix::fs::symlink("tmp/report", home.join("notes")).unwrap();
            let name = Path::new("/ssh:testhost:notes");
            let saved = fake.save(name, "text", &expecting(Expect::Absent)).unwrap();
            assert_eq!(saved.how, How::Create, "{label}");
            assert_eq!(std::fs::read(home.join("tmp/report")).unwrap(), b"text");
            assert!(home.join("notes").is_symlink());
            assert!(!Path::new("/tmp/report").exists());
            let real = std::fs::canonicalize(home.join("tmp/report")).unwrap();
            let expected = format!("/ssh:testhost:{}", real.display());
            assert_eq!(saved.referent, Some(PathBuf::from(expected)), "{label}");

            std::fs::create_dir_all(home.join("work")).unwrap();
            std::fs::create_dir_all(home.join("repo/sub")).unwrap();
            std::os::unix::fs::symlink("../repo/sub", home.join("work/jump")).unwrap();
            std::os::unix::fs::symlink("jump/../notes", home.join("work/link")).unwrap();
            let link = Path::new("/ssh:testhost:work/link");
            fake.save(link, "deep", &expecting(Expect::Absent)).unwrap();
            assert_eq!(
                std::fs::read(home.join("repo/notes")).unwrap(),
                b"deep",
                "{label}"
            );
            assert!(!home.join("work/notes").exists());
        }
    }

    /// The fake `chmod` simulates a competing writer just after transfer.
    #[test]
    fn a_file_made_on_a_host_during_the_transfer_is_kept() {
        let fake = Fake::new("late-creator");
        let path = fake.dir.join("home/notes");
        std::os::unix::fs::symlink("notes", fake.dir.join("home/link")).unwrap();
        write_tool(
            &fake.dir.join("bin"),
            "chmod",
            "#!/bin/sh\nprintf theirs > \"$HOME/notes\"\nPATH=/usr/bin:/bin exec chmod \"$@\"\n",
        );
        for name in ["/ssh:testhost:notes", "/ssh:testhost:link"] {
            let err = fake
                .save(Path::new(name), "ours", &expecting(Expect::Absent))
                .unwrap_err();
            assert!(super::super::not_as_expected(&err), "{name}: {err}");
            assert_eq!(std::fs::read(&path).unwrap(), b"theirs", "{name}");
            assert_eq!(fake.stages("home"), [""; 0]);
            std::fs::remove_file(&path).unwrap();
        }
    }

    const RIVALS: [(&str, &str); 3] = [
        (
            "replaced",
            "printf theirs > \"$HOME/other\"; mv -f \"$HOME/other\" \"$HOME/notes\"",
        ),
        ("rewritten", "printf theirs > \"$HOME/notes\""),
        ("linked", "ln \"$HOME/notes\" \"$HOME/twin\""),
    ];

    /// Sync is the last step before the rename.
    #[test]
    fn a_file_changed_on_a_host_before_the_new_one_takes_its_name_is_kept() {
        for (label, missing) in SOURCES {
            for (what, act) in RIVALS {
                let fake = Fake::without(&format!("late-{what}-{label}"), missing);
                let path = fake.dir.join("home/notes");
                std::fs::write(&path, "the old text").unwrap();
                let name = Path::new("/ssh:testhost:notes");
                let stat = fake.run(fake.vfs.stat(name)).unwrap();
                write_tool(
                    &fake.dir.join("bin"),
                    "perl",
                    &format!(
                        "#!/bin/sh\nPATH=/usr/bin:/bin\nfor last do :; done\n\
                         case $last in *.tmp.ned.*) {act};; esac\nexec perl \"$@\"\n"
                    ),
                );
                let request = fake.expect_file(name, &stat);
                let err = fake.save(name, "ours", &request).unwrap_err();
                assert!(super::super::not_as_expected(&err), "{label} {what}: {err}");
                let text = std::fs::read_to_string(&path).unwrap();
                let kept = if what == "linked" {
                    "the old text"
                } else {
                    "theirs"
                };
                assert_eq!(text, kept, "{label} {what}");
                assert_eq!(fake.stages("home"), [""; 0]);
            }
        }
    }

    #[test]
    fn a_file_changed_on_a_host_before_a_write_in_place_is_kept() {
        for (what, act) in RIVALS {
            for perl in [true, false] {
                let fake = Fake::new(&format!("late-in-place-{what}-{perl}"));
                let bin = fake.dir.join("bin");
                let (path, old) = (fake.dir.join("home/notes"), fake.dir.join("home/old"));
                std::fs::write(&path, "the old text").unwrap();
                std::fs::hard_link(&path, &old).unwrap();
                // The safety copy's rename lets the rival act just before the in-place write.
                if perl {
                    std::fs::write(
                        fake.dir.join("Rival.pm"),
                        "package Rival; BEGIN { *CORE::GLOBAL::rename = sub { system($ENV{RIVAL}); \
                         CORE::rename($_[0], $_[1]) } } 1;\n",
                    )
                    .unwrap();
                    write_tool(
                        &bin,
                        "perl",
                        &format!(
                            "#!/bin/sh\nRIVAL='{act}'; export RIVAL\n\
                             PATH=/usr/bin:/bin exec perl -I'{}' -MRival \"$@\"\n",
                            fake.dir.display()
                        ),
                    );
                } else {
                    write_tool(&bin, "perl", "#!/bin/sh\nexit 1\n");
                    write_tool(
                        &bin,
                        "mv",
                        &format!(
                            "#!/bin/sh\nPATH=/usr/bin:/bin\ncase \"$*\" in *.part*) {act};; esac\nexec mv \"$@\"\n"
                        ),
                    );
                }
                let name = Path::new("/ssh:testhost:notes");
                let stat = fake.run(fake.vfs.stat(name)).unwrap();
                let err = fake
                    .save(name, "ours", &expecting(Expect::of(Some(&stat))))
                    .unwrap_err();
                assert!(super::super::not_as_expected(&err), "{what} {perl}: {err}");
                let texts = [&path, &old].map(|file| std::fs::read_to_string(file).unwrap());
                let kept = match what {
                    "replaced" => ["theirs", "the old text"],
                    "rewritten" => ["theirs", "theirs"],
                    _ => ["the old text", "the old text"],
                };
                assert_eq!(texts, kept, "{what} {perl}");
                assert_eq!(
                    fake.copies(),
                    Vec::<PathBuf>::new(),
                    "{what} {perl}: no copy is needed"
                );
            }
        }
    }

    #[test]
    fn a_host_does_not_report_another_writers_metadata_with_the_saved_text() {
        for (what, act) in &RIVALS[..2] {
            for perl in [true, false] {
                let fake = Fake::new(&format!("later-{what}-{perl}"));
                let bin = fake.dir.join("bin");
                let path = fake.dir.join("home/notes");
                std::fs::write(&path, "the old text").unwrap();
                std::fs::hard_link(&path, fake.dir.join("home/old")).unwrap();
                let (tool, last) = if perl {
                    ("perl", "*ned-save-copies*")
                } else {
                    write_tool(&bin, "perl", "#!/bin/sh\nexit 1\n");
                    ("rm", "*ned-save-copies*")
                };
                write_tool(
                    &bin,
                    tool,
                    &format!(
                        "#!/bin/sh\nPATH=/usr/bin:/bin\n{tool} \"$@\" || exit\ncase \"$*\" in {last}) {act};; esac\n"
                    ),
                );
                let name = Path::new("/ssh:testhost:notes");
                // Match the competing write's length.
                let saved = fake.save(name, "mine!!", &SaveRequest::default()).unwrap();
                assert_eq!(std::fs::read(&path).unwrap(), b"theirs", "{what} {perl}");
                assert_eq!((saved.stat.id, saved.stat.mtime), (None, None), "{what} {perl}");
            }
        }
    }

    #[test]
    fn a_file_put_over_a_new_one_on_a_host_is_neither_written_nor_removed() {
        for fails in [false, true] {
            let fake = Fake::new(&format!("over-new-{fails}"));
            let bin = fake.dir.join("bin");
            write_tool(&bin, "perl", "#!/bin/sh\nexit 1\n");
            write_tool(
                &bin,
                "mv",
                "#!/bin/sh\ncase $1 in *T*) echo \"mv: illegal option -- T\" >&2; exit 1;; esac\n\
                 PATH=/usr/bin:/bin exec mv \"$@\"\n",
            );
            let ending = if fails {
                "echo \"cat: No space left on device\" >&2; exit 1"
            } else {
                "exec cat \"$@\""
            };
            write_tool(
                &bin,
                "cat",
                &format!(
                    "#!/bin/sh\nPATH=/usr/bin:/bin\ncase $2 in *.tmp.ned.*) {}; {ending};; esac\nexec cat \"$@\"\n",
                    RIVALS[0].1
                ),
            );
            let name = Path::new("/ssh:testhost:notes");
            let saved = fake.save(name, "mine!!", &expecting(Expect::Absent));
            assert_eq!(std::fs::read(fake.dir.join("home/notes")).unwrap(), b"theirs");
            assert_eq!(fake.stages("home"), [""; 0]);
            if fails {
                assert!(saved.is_err());
            } else {
                let stat = saved.unwrap().stat;
                assert_eq!((stat.id, stat.mtime), (None, None));
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_save_on_a_host_keeps_the_files_attributes() {
        use super::super::xattr;
        let fake = Fake::new("attributes");
        let bin = fake.dir.join("bin");
        let path = fake.dir.join("home/notes");
        let name = Path::new("/ssh:testhost:notes");
        std::fs::write(&path, "old").unwrap();
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        let tagged = xattr::set(&file, c"user.tag", b"kept").is_ok();
        drop(file);
        let attribute = || {
            xattr::value(&std::fs::File::open(&path).unwrap(), c"user.tag")
                .ok()
                .flatten()
        };
        const BROKEN: &str = "#!/bin/sh\ncase $1 in --help) echo --attributes-only; exit;; --attributes-only) \
                              exit 1;; esac\nPATH=/usr/bin:/bin exec cp \"$@\"\n";
        for broken in [false, true] {
            if broken {
                write_tool(&bin, "cp", BROKEN);
            }
            let saved = fake.save(name, "new", &SaveRequest::default()).unwrap();
            if broken {
                assert_eq!(saved.how, How::InPlace);
            }
            if tagged {
                assert_eq!(attribute().as_deref(), Some(b"kept".as_slice()), "{broken}");
            }
        }
        write_tool(
            &bin,
            "cp",
            "#!/bin/sh\ncase $1 in --*) echo \"cp: illegal option\" >&2; exit 64;; esac\n\
             PATH=/usr/bin:/bin exec cp \"$@\"\n",
        );
        for (mark, names, list, how) in [
            (" ", "", 0, How::Replace),
            ("+", "", 0, How::InPlace),
            ("@", "com.apple.provenance", 0, How::Replace),
            ("@", "com.apple.provenance\\ncom.example.tag", 0, How::InPlace),
            ("@", "com.apple.provenance", 1, How::InPlace),
        ] {
            write_tool(
                &bin,
                "ls",
                &format!(
                    "#!/bin/sh\nfor last do :; done\nmark=\"{mark}\"; case $last in *.tmp.ned.*) mark=\" \";; esac\n\
                     echo \"-rw-r--r--$mark 1 me me 3 Dec 24 12:00 $last\"\n\
                     case $1 in *e*) [ {list} = 0 ] || echo \" 0: user:you allow read\";; esac\n"
                ),
            );
            write_tool(&bin, "xattr", &format!("#!/bin/sh\nprintf \"{names}\\n\"\n"));
            let saved = fake.save(name, "newer", &SaveRequest::default()).unwrap();
            assert_eq!(saved.how, how, "{mark} {names} {list}");
            assert_eq!(std::fs::read(&path).unwrap(), b"newer");
        }
    }

    #[test]
    fn a_drop_during_a_write_in_place_names_the_copy_and_the_host_goes_on() {
        let fake = Fake::new("drop-in-place");
        let (a, b) = (fake.dir.join("home/a"), fake.dir.join("home/b"));
        std::fs::write(&a, "the old text").unwrap();
        std::fs::hard_link(&a, &b).unwrap();
        let name = Path::new("/ssh:testhost:a");
        fake.run(fake.vfs.stat(name)).unwrap();
        std::fs::write(fake.dir.join("state/.drop"), "ned-save-copies").unwrap();
        write_tool(
            &fake.dir.join("bin"),
            "perl",
            "#!/bin/sh\ncase \"$*\" in *ned-save-copies*) kill -HUP $PPID;; esac\n\
             PATH=/usr/bin:/bin exec perl \"$@\"\n",
        );
        let err = fake.save(name, "new", &SaveRequest::default()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotConnected);
        assert!(
            err.to_string()
                .contains(&fake.dir.join("state/var").display().to_string()),
            "{err}"
        );
        let rc = fake.dir.join("state/out.rc");
        let deadline = Instant::now() + Duration::from_secs(10);
        while std::fs::read(&rc).unwrap_or_default().is_empty() {
            assert!(
                Instant::now() < deadline,
                "the script goes on without its connection"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(std::fs::read(&rc).unwrap(), b"0\n");
        assert_eq!(std::fs::read(&b).unwrap(), b"new");
    }

    #[test]
    fn a_failed_write_in_place_on_a_host_names_the_copy() {
        for perl in [true, false] {
            let fake = Fake::new(&format!("fail-in-place-{perl}"));
            let bin = fake.dir.join("bin");
            let (a, b) = (fake.dir.join("home/a"), fake.dir.join("home/b"));
            std::fs::write(&a, "the old text").unwrap();
            std::fs::hard_link(&a, &b).unwrap();
            if perl {
                // The file is shortened behind the save's back, as a full disk would leave it.
                std::fs::write(
                    fake.dir.join("Short.pm"),
                    "package Short; BEGIN { *CORE::GLOBAL::syswrite = sub { $n++ ? do { $! = 28; undef } : \
                     CORE::syswrite($_[0], $_[1], $_[2], $_[3]) } } 1;\n",
                )
                .unwrap();
                write_tool(
                    &bin,
                    "perl",
                    &format!(
                        "#!/bin/sh\nPATH=/usr/bin:/bin exec perl -I'{}' -MShort \"$@\"\n",
                        fake.dir.display()
                    ),
                );
            } else {
                write_tool(&bin, "perl", "#!/bin/sh\nexit 1\n");
                write_tool(
                    &bin,
                    "cat",
                    "#!/bin/sh\ncase $2 in */text|*.tmp.ned.*) echo \"cat: No space left on device\" >&2; \
                     exit 1;; esac\nPATH=/usr/bin:/bin exec cat \"$@\"\n",
                );
            }
            let err = fake
                .save(Path::new("/ssh:testhost:a"), "new", &SaveRequest::default())
                .unwrap_err();
            let copies = fake.copies();
            assert_eq!(copies.len(), 1, "{perl}: {err}");
            assert_eq!(std::fs::read(&copies[0]).unwrap(), b"the old text", "{perl}");
            assert!(
                err.to_string().ends_with(&copies[0].display().to_string()),
                "{err}"
            );
        }
    }

    #[test]
    fn another_users_link_in_a_shared_directory_of_a_host_is_not_followed() {
        for (label, missing) in SOURCES {
            let fake = Fake::without(&format!("hop-{label}"), missing);
            let target = fake.dir.join("home/target");
            std::fs::write(&target, "kept").unwrap();
            let shared = fake.dir.join("shared");
            std::fs::create_dir(&shared).unwrap();
            set_mode(&shared, 0o1777);
            std::os::unix::fs::symlink(&target, shared.join("link")).unwrap();
            let name = fake.name("shared/link");
            fake.run(fake.vfs.stat(&name)).unwrap();

            // A private /tmp can belong to the test user. Give just the link a distinct
            // owner on the fake host, keeping the real directory mode and owner.
            let owner = crate::dirs::user_id() + 1;
            let bin = fake.dir.join("bin");
            let probe = fake.vfs.probe(&RemoteName::parse(&name).unwrap()).unwrap();
            let (tool, uid_field) = match probe.attributes {
                AttributeSource::Find => ("find", 5),
                AttributeSource::Ls => ("ls", 3),
                _ => ("stat", 4),
            };
            write_tool(
                &bin,
                tool,
                &format!(
                    r#"#!/bin/sh
PATH=/usr/bin:/bin
case " $* " in
  *" ./link "*) {tool} "$@" | awk 'NF >= 6 {{ ${uid_field} = {owner} }} {{ print }}' ;;
  *) exec {tool} "$@" ;;
esac
"#
                ),
            );
            let err = fake.save(&name, "newer", &SaveRequest::default()).unwrap_err();
            assert!(
                err.to_string().contains("a link another user owns"),
                "{label}: {err}"
            );
            assert_eq!(std::fs::read(&target).unwrap(), b"kept", "{label}");
            write_tool(&bin, "id", &format!("#!/bin/sh\necho {owner}\n"));
            fake.save(&name, "new", &SaveRequest::default())
                .expect("the user's own link");
            assert_eq!(std::fs::read(&target).unwrap(), b"new", "{label}");
        }
    }

    #[test]
    fn a_link_changed_on_a_host_during_the_save_fails_it() {
        for (label, missing) in SOURCES {
            for (to, removed) in [("b", false), ("gone", true)] {
                let fake = Fake::without(&format!("retarget-{label}-{to}"), missing);
                let home = fake.dir.join("home");
                std::os::unix::fs::symlink("a", home.join("link")).unwrap();
                std::fs::write(home.join("b"), "theirs").unwrap();
                // The script syncs the directory once the file has its name.
                write_tool(
                    &fake.dir.join("bin"),
                    "perl",
                    &format!(
                        "#!/bin/sh\nPATH=/usr/bin:/bin perl \"$@\"; s=$?\nfor last do :; done\n\
                         [ \"$last\" = . ] && ln -sfn {to} \"$HOME/link\"\nexit $s\n"
                    ),
                );
                let name = Path::new("/ssh:testhost:link");
                let err = fake.save(name, "ours", &expecting(Expect::Absent)).unwrap_err();
                let astray = Astray::of(&err).unwrap_or_else(|| panic!("{label}: {err}"));
                let real = std::fs::canonicalize(&home).unwrap().join("a");
                let at = PathBuf::from(format!("/ssh:testhost:{}", real.display()));
                assert_eq!(astray, &Astray::new(name, Some(at), removed), "{label}");
                assert_eq!(std::fs::read(home.join("a")).unwrap(), b"ours");
                assert_eq!(std::fs::read(home.join("b")).unwrap(), b"theirs");
            }
        }
    }

    #[test]
    fn a_new_file_on_a_host_without_perl_or_a_quiet_move_is_exclusive() {
        for (label, missing) in SOURCES {
            let fake = Fake::without(&format!("bare-{label}"), missing);
            let bin = fake.dir.join("bin");
            write_tool(&bin, "perl", "#!/bin/sh\nexit 1\n");
            write_tool(
                &bin,
                "mv",
                "#!/bin/sh\ncase $1 in *T*) echo \"mv: illegal option -- T\" >&2; exit 1;; esac\n\
                 PATH=/usr/bin:/bin exec mv \"$@\"\n",
            );
            let name = Path::new("/ssh:testhost:notes");
            let request = SaveRequest {
                new_file_mode: Some(0o600),
                no_follow: true,
                ..expecting(Expect::Absent)
            };
            let saved = fake.save(name, "text", &request).unwrap();
            assert_eq!(saved.how, How::Create, "{label}");
            let path = fake.dir.join("home/notes");
            assert_eq!(std::fs::read(&path).unwrap(), b"text");
            assert_eq!(saved.stat, fake.run(fake.vfs.stat(name)).unwrap(), "{label}");
            assert_eq!(mode_of(&path), 0o600);
            assert_eq!(std::fs::read_dir(fake.dir.join("home")).unwrap().count(), 1);
            let err = fake.save(name, "again", &request).unwrap_err();
            assert!(super::super::not_as_expected(&err), "{label}: {err}");
        }
    }

    #[test]
    fn names_with_dashes_and_a_cdpath_do_not_mislead_a_save() {
        for (label, missing) in SOURCES {
            let fake = Fake::without(&format!("dash-{label}"), missing);
            let home = fake.dir.join("home");
            // Without `mv -T` the script takes its BSD forms, whose `mv` has `-h`.
            write_tool(
                &fake.dir.join("bin"),
                "mv",
                "#!/bin/sh\ncase $1 in *T*) echo \"mv: illegal option -- T\" >&2; exit 1;; -fh) shift; \
                 set -- -f \"$@\";; esac\nPATH=/usr/bin:/bin exec mv \"$@\"\n",
            );
            for dir in ["-d", "other/-d"] {
                std::fs::create_dir_all(home.join(dir)).unwrap();
            }
            let ssh = FAKE_SSH.replacen("#!/bin/sh\n", "#!/bin/sh\nCDPATH=$HOME/other; export CDPATH\n", 1);
            write_tool(&fake.dir.join("bin"), "ssh", &ssh);
            for file in ["-", "-x", "-d/-n"] {
                let name = PathBuf::from(format!("/ssh:testhost:{file}"));
                for (text, how) in [("first", How::Create), ("second", How::Replace)] {
                    let saved = fake.save(&name, text, &SaveRequest::default());
                    let saved = saved.unwrap_or_else(|err| panic!("{label} {file}: {err}"));
                    assert_eq!(saved.how, how, "{label} {file}");
                    assert_eq!(std::fs::read(home.join(file)).unwrap(), text.as_bytes());
                }
            }
            assert_eq!(std::fs::read_dir(home.join("other/-d")).unwrap().count(), 0);
        }
    }

    #[test]
    fn a_command_that_exits_with_255_itself_runs_once() {
        let fake = Fake::new("exit255");
        let name = RemoteName::parse(&fake.name("")).expect("a name");
        let conn = fake.vfs.connection(&name);
        let ran = fake.dir.join("ran");
        let script = format!("echo ran >> '{}'; exit 255", ran.display());
        let argv = ["sh", "-c", &script].map(OsString::from);
        let out = fake.run(conn.exec(&argv, None, &[])).expect("a run");
        assert_eq!(out.status, ProcessExit::Code(255));
        assert_eq!(std::fs::read_to_string(&ran).expect("ran"), "ran\n", "once");
        assert_eq!(
            fake.kinds(),
            [ConnectionEventKind::Opening, ConnectionEventKind::Opened],
            "no reconnection"
        );
    }

    #[test]
    fn only_the_known_entry_of_a_host_is_moved_or_removed() {
        let fake = Fake::new("known");
        let (path, other) = (fake.dir.join("home/entry"), fake.dir.join("home/other"));
        let (name, to) = (fake.name("home/entry"), fake.name("home/moved"));
        let known = || fake.run(fake.vfs.lstat(&name)).unwrap();
        let removed = |known: &Stat| fake.run(fake.vfs.remove_known(&name, known));
        let moved = |known: &Stat| fake.run(fake.vfs.rename_known(&name, &to, known));
        std::fs::write(&path, b"known").unwrap();
        std::fs::write(&other, b"other").unwrap();
        let file = known();
        std::fs::remove_file(&path).unwrap();
        assert!(removed(&file).is_err(), "nothing");
        std::os::unix::fs::symlink(&other, &path).unwrap();
        assert!(removed(&file).is_err(), "a link");
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"written since").unwrap();
        assert!(removed(&file).is_err(), "another file");
        assert_eq!(std::fs::read(&path).unwrap(), b"written since");
        assert_eq!(std::fs::read(&other).unwrap(), b"other");
        removed(&known()).unwrap();
        assert!(!path.exists());

        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("kept"), b"kept").unwrap();
        assert!(removed(&file).is_err(), "a directory");
        let directory = known();
        std::fs::write(path.join("another"), b"").unwrap();
        moved(&directory).unwrap();
        assert_eq!(std::fs::read(fake.dir.join("home/moved/kept")).unwrap(), b"kept");
        std::fs::create_dir(&path).unwrap();
        std::fs::remove_dir_all(fake.dir.join("home/moved")).unwrap();
        assert!(moved(&directory).is_err(), "another directory");
        assert!(path.exists());
    }

    #[test]
    fn a_rename_that_would_have_to_copy_is_refused() {
        for (label, python, able) in [
            (
                "known-devices",
                "#!/bin/sh\n[ \"$#\" -eq 4 ] && exit 0\necho 'Invalid cross-device link' >&2\nexit 1\n",
                true,
            ),
            ("known-no-python", "#!/bin/sh\nexit 127\n", false),
        ] {
            let fake = Fake::new(label);
            write_tool(&fake.dir.join("bin"), "python3", python);
            let home = fake.dir.join("home");
            std::fs::create_dir(home.join("dir")).unwrap();
            std::fs::write(home.join("dir/kept"), b"kept").unwrap();
            std::fs::write(home.join("file"), b"kept").unwrap();
            let can = fake.run(fake.vfs.can_rename_known(&fake.name("home/file")));
            assert_eq!(can.is_ok(), able, "{can:?}");
            for entry in ["home/dir", "home/file"] {
                let (name, to) = (fake.name(entry), fake.name("home/moved"));
                let known = fake.run(fake.vfs.lstat(&name)).unwrap();
                let err = fake.run(fake.vfs.rename_known(&name, &to, &known)).unwrap_err();
                assert!(!home.join("moved").exists(), "no claim is left: {err}");
            }
            assert_eq!(std::fs::read(home.join("dir/kept")).unwrap(), b"kept");
            assert_eq!(std::fs::read(home.join("file")).unwrap(), b"kept");
        }
    }

    #[test]
    fn a_name_taken_just_before_the_host_renames_is_kept() {
        let fake = Fake::new("known-last");
        write_tool(
            &fake.dir.join("bin"),
            "python3",
            r#"#!/bin/sh
if [ "$#" -gt 4 ]; then printf theirs > "$6"; fi
PATH=/usr/bin:/bin
exec python3 "$@"
"#,
        );
        let home = fake.dir.join("home");
        std::fs::write(home.join("file"), b"ours").unwrap();
        let (from, to) = (fake.name("home/file"), fake.name("home/taken"));
        let known = fake.run(fake.vfs.lstat(&from)).unwrap();
        let err = fake.run(fake.vfs.rename_known(&from, &to, &known)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        assert_eq!(std::fs::read(home.join("file")).unwrap(), b"ours");
        assert_eq!(std::fs::read(home.join("taken")).unwrap(), b"theirs");
    }

    #[test]
    fn the_host_never_changes_a_file_below_a_link() {
        let fake = Fake::new("known-link");
        let home = fake.dir.join("home");
        std::fs::create_dir(home.join("dir")).unwrap();
        std::fs::write(home.join("dir/file"), b"ours").unwrap();
        let from = fake.name("home/dir/file");
        let known = fake.run(fake.vfs.lstat(&from)).unwrap();
        std::fs::rename(home.join("dir"), home.join("other")).unwrap();
        std::os::unix::fs::symlink("other", home.join("dir")).unwrap();
        let to = fake.name("home/moved");
        fake.run(fake.vfs.remove_known(&from, &known)).unwrap_err();
        fake.run(fake.vfs.rename_known(&from, &to, &known)).unwrap_err();
        let new = fake.name("home/dir/sub/new");
        fake.run(fake.vfs.create_direct(&new, FileKind::File))
            .unwrap_err();
        assert!(!home.join("other/sub").exists());
        assert_eq!(std::fs::read(home.join("other/file")).unwrap(), b"ours");
    }

    #[test]
    fn a_delete_with_only_a_time_compares_every_digit() {
        let fake = Fake::without("known-time", &["find", "stat"]);
        let path = fake.dir.join("home/entry");
        let name = fake.name("home/entry");
        std::fs::write(&path, b"known").unwrap();
        let clock = |digit| {
            let row = format!(
                r#"#!/bin/sh
for path do :; done
if [ "$path" = / ]; then echo 'drwxr-xr-x 1 0 0 5 1700000000.0 /'
else echo '-rw-r--r-- 1 0 0 5 1700000000.12345678{digit} entry'; fi
"#
            );
            write_tool(&fake.dir.join("bin"), "ls", &row);
        };
        clock(1);
        let known = fake.run(fake.vfs.lstat(&name)).unwrap();
        clock(2);
        fake.run(fake.vfs.remove_known(&name, &known)).unwrap_err();
        assert_eq!(std::fs::read(&path).unwrap(), b"known");
        clock(1);
        fake.run(fake.vfs.remove_known(&name, &known)).unwrap();
    }

    /// POSIX `ls` gives no file ID and only minute precision.
    #[test]
    fn a_file_its_host_cannot_tell_from_another_is_not_removed() {
        let fake = Fake::with_posix_ls("known-coarse");
        let path = fake.dir.join("home/entry");
        let name = fake.name("home/entry");
        std::fs::write(&path, b"known").unwrap();
        let time = std::fs::metadata(&path).unwrap().modified().unwrap();
        let known = fake.run(fake.vfs.lstat(&name)).unwrap();
        assert_eq!((known.id, known.tells_apart()), (None, false));
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"other").unwrap();
        super::super::ops::set_file_time(&path, time).unwrap();
        fake.run(fake.vfs.remove_known(&name, &known)).unwrap_err();
        assert_eq!(std::fs::read(&path).unwrap(), b"other");
    }

    #[test]
    fn cleanup_drops_the_title_lookup_but_keeps_a_concurrent_workspace_lookup() {
        for with_workspace in [false, true] {
            let fake = Fake::new("cleanup-batch");
            std::fs::write(fake.dir.join("home/.project"), "").unwrap();
            let conn = fake.vfs.connection(&name("/ssh:testhost:~/").unwrap());
            within(&fake, async {
                conn.open().await.unwrap();
                // Hold each lookup after it takes the probe, before it starts SSH.
                let mut sessions = Vec::new();
                for _ in 0..SESSIONS {
                    sessions.push(conn.sessions.acquire(None).await.unwrap());
                }
                let markers = || conn.stat_paths(|home| vec![home.join(".project")]);
                let mut title = Box::pin(conn.until_cleanup(markers()));
                assert!(futures_util::poll!(&mut title).is_pending());
                let mut workspace = Box::pin(markers());
                if with_workspace {
                    assert!(futures_util::poll!(&mut workspace).is_pending());
                }
                let (closed, result) = tokio::join!(fake.vfs.forget(conn.key()), title);
                assert!(closed.unwrap());
                assert!(result.is_none());
                assert_eq!(fake.log().contains("stop testhost"), !with_workspace);
                drop(sessions);
                if with_workspace {
                    let (_, stats) = workspace.await.unwrap();
                    assert!(stats[0].is_ok());
                }
                assert!(conn.until_cleanup(std::future::ready(())).await.is_none());
                assert_eq!(fake.log().matches("open testhost").count(), 1);
            })
            .unwrap();
        }
    }

    #[test]
    fn cleanup_joins_an_abandoned_stat_opening_and_retires_queued_stats() {
        let fake = Fake::new("aborted-open");
        let path = fake.name("file");
        let conn = fake.vfs.connection(&RemoteName::parse(&path).unwrap());
        std::fs::write(fake.dir.join("state/.password"), "right").unwrap();
        write_tool(
            &fake.dir.join("bin"),
            "askpass",
            r#"#!/bin/sh
echo asked >> "$FAKE_SSH_LOG"
exec sleep 60
"#,
        );
        fake.run(async {
            let mut stat = fake.vfs.stat(&path);
            tokio::select! {
                result = &mut stat => panic!("stat ended before cleanup: {result:?}"),
                result = tokio::time::timeout(Duration::from_secs(10), async {
                    while !fake.log().contains("asked") {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }) => result.unwrap(),
            }
            let name = RemoteName::parse(&path).unwrap();
            let mut queued = Box::pin(conn.stat(name.clone()));
            let mut waiting = Box::pin(conn.stat(name));
            assert!(futures_util::poll!(&mut queued).is_pending());
            assert!(futures_util::poll!(&mut waiting).is_pending());
            assert_eq!(conn.stats.lock().waiting.len(), 2);
            drop((stat, queued));
            let handle = conn.running.lock().as_ref().unwrap().1.clone();
            tokio::time::timeout(Duration::from_secs(5), fake.vfs.forget(conn.key()))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), waiting)
                    .await
                    .unwrap()
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::Interrupted
            );
            assert_eq!(fake.log().lines().filter(|line| *line == "asked").count(), 1);
            assert!(fake.log().lines().any(|line| line.starts_with("stop ")));
            assert!(conn.running.lock().is_none());
            assert!(handle.is_finished());
            assert!(conn.probe().is_none());
            std::fs::remove_file(fake.dir.join("state/.password")).unwrap();
            std::fs::write(fake.dir.join("file"), "text").unwrap();
            assert_eq!(fake.vfs.stat(&path).await.unwrap().len, 4);
        });
    }

    #[test]
    fn a_failed_destination_sync_keeps_both_files_in_either_direction() {
        use super::local_move_tests::{FailingMove, Failure};

        let fake = Fake::new("move-sync");
        std::fs::write(
            fake.dir.join("state/testhost.connection"),
            "127.0.0.1 50000 127.0.0.1 22",
        )
        .unwrap();
        write_tool(
            &fake.dir.join("bin"),
            "perl",
            r#"#!/bin/sh
for p do :; done
case "$*" in *"fsync:"*) if [ -d "$p" ]; then echo "Input/output error" >&2; exit 1; fi;; esac
PATH=/usr/bin:/bin exec perl "$@"
"#,
        );
        let mut routed = fake.routed();
        routed.local = Arc::new(FailingMove(routed.local, Failure::Sync));
        let err = fake
            .run(routed.write_exclusive(&fake.name("backup"), Bytes::from_static(b"old"), None))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Input/output error") && err.contains("Kept the source"),
            "{err}"
        );
        assert_eq!(std::fs::read(fake.dir.join("backup")).unwrap(), b"old");

        let local = fake.dir.join("local");
        let remote = fake.name("remote");
        for (from, to) in [(&local, &remote), (&remote, &local)] {
            let source = fake.dir.join(from.file_name().unwrap());
            let dest = fake.dir.join(to.file_name().unwrap());
            for replace in [false, true] {
                std::fs::write(&source, "new").unwrap();
                if replace {
                    std::fs::write(&dest, "old").unwrap();
                }
                fake.run(routed.rename(from, to)).unwrap_err();
                assert_eq!(std::fs::read(&source).unwrap(), b"new");
                assert_eq!(std::fs::read(&dest).unwrap(), b"new");
                std::fs::remove_file(&dest).unwrap();
                std::fs::remove_file(&source).unwrap();
            }
        }
    }

    #[test]
    fn a_move_without_a_remote_session_id_leaves_both_names_alone() {
        let fake = Fake::new("move-no-session");
        let source = fake.dir.join("source");
        let local = fake.dir.join("local");
        std::fs::write(&source, "first").unwrap();
        std::fs::write(&local, "mine").unwrap();
        let routed = fake.routed();
        let err = fake.run(routed.rename(&fake.name("source"), &local)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        assert_eq!(std::fs::read(&source).unwrap(), b"first");
        assert_eq!(std::fs::read(&local).unwrap(), b"mine");
    }

    #[test]
    fn a_reconnect_between_lookup_and_read_cannot_redirect_a_move() {
        let fake = Fake::new("move-reconnect");
        let session = fake.dir.join("state/testhost.connection");
        std::fs::write(session, "127.0.0.1 50000 127.0.0.1 22").unwrap();
        let original = fake.dir.join("home/source");
        let next = fake.dir.join("next");
        std::fs::create_dir(&next).unwrap();
        std::fs::write(&original, "first").unwrap();
        std::fs::write(next.join("source"), "other").unwrap();
        // The first batch command looks up the source. The next login has a different home.
        let script = FAKE_SSH.replace(
            r#"exec /bin/sh -c "$line""#,
            r#"if [ "$batch" = yes ] && [ ! -f "$FAKE_SSH_STATE/home" ]; then
  /bin/sh -c "$line" || exit $?
  printf '%s' "$HOME/../next" > "$FAKE_SSH_STATE/home"
  echo '127.0.0.1 50001 127.0.0.1 22' > "$master.connection"
  exit 0
fi
exec /bin/sh -c "$line""#,
        );
        write_tool(&fake.dir.join("bin"), "ssh", &script);
        let routed = fake.routed();
        let local = fake.dir.join("local");
        let result = fake.run(routed.rename(Path::new("/ssh:testhost:~/source"), &local));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotConnected);
        assert!(!local.exists());
        assert_eq!(std::fs::read(&original).unwrap(), b"first");
        assert_eq!(std::fs::read(next.join("source")).unwrap(), b"other");
    }

    #[test]
    fn a_held_move_keeps_a_replaced_source_and_never_deletes_in_a_new_session() {
        for case in [
            "upload",
            "download",
            "new-login",
            "local-link",
            "remote-link",
            "coarse",
            "printf",
            "rewrite",
        ] {
            let fake = Fake::new(case);
            let session = fake.dir.join("state/testhost.connection");
            std::fs::write(&session, "127.0.0.1 50000 127.0.0.1 22").unwrap();
            let original = fake.dir.join("home/source");
            std::fs::write(&original, "first").unwrap();
            let local = fake.dir.join("local");
            let referent = fake.dir.join("referent");
            let link = matches!(case, "local-link" | "remote-link");
            if link {
                std::fs::write(&local, "approved").unwrap();
                std::fs::write(&referent, "untouched").unwrap();
            }
            let rewrite = matches!(case, "coarse" | "printf" | "rewrite");
            if matches!(case, "coarse" | "printf") {
                write_tool(&fake.dir.join("bin"), "find", "#!/bin/sh\nexit 1\n");
            }
            if case == "coarse" {
                write_tool(
                    &fake.dir.join("bin"),
                    "stat",
                    r#"#!/bin/sh
PATH=/usr/bin:/bin
for arg do [ "$arg" != --printf ] || exit 1; done
if stat -c %f -- / >/dev/null 2>&1; then exec stat "$@"; fi
[ "$1" = -L ] && shift
[ "$1" = -c ] || exit 1
fmt=$2; shift 2
case "$fmt" in
  %f) exec stat -f %Xp "$@" ;;
  %d) exec stat -f %d "$@" ;;
  *) exec stat -f '%Xp %z %m %u %g %l %d %i 0 0' "$@" ;;
esac
"#,
                );
            }
            let (from, to, tool) = if matches!(case, "upload" | "remote-link") {
                (original.clone(), fake.name("local"), "cat")
            } else {
                (PathBuf::from("/ssh:testhost:~/source"), local.clone(), "head")
            };
            write_tool(
                &fake.dir.join("bin"),
                tool,
                r#"#!/bin/sh
PATH=/usr/bin:/bin
case "$0:$4" in
  */head:*/source) head "$@" || exit 1 ;;
  */cat:) if [ "$#" -gt 0 ]; then exec cat "$@"; fi; cat || exit 1 ;;
  *) exec "${0##*/}" "$@" ;;
esac
: > "$FAKE_SSH_STATE/transferring"
while [ ! -f "$FAKE_SSH_STATE/release" ]; do sleep 0.01; done
"#,
            );
            let routed = fake.routed();
            let (result, changed) = fake.run(async {
                let replace = async {
                    let marker = fake.dir.join("state/transferring");
                    let start = Instant::now();
                    while !marker.exists() && start.elapsed() < Duration::from_secs(10) {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    let changed = if case == "new-login" {
                        std::fs::write(&session, "127.0.0.1 50001 127.0.0.1 22").unwrap();
                        fake.change_home().join("source")
                    } else {
                        original.clone()
                    };
                    if link {
                        std::fs::remove_file(&local).unwrap();
                        std::os::unix::fs::symlink(&referent, &local).unwrap();
                    } else if rewrite {
                        let time = std::fs::metadata(&changed).unwrap().modified().unwrap();
                        std::fs::write(&changed, "later").unwrap();
                        super::super::ops::set_file_time(&changed, time).unwrap();
                    } else {
                        let saved = fake.dir.join("saved");
                        std::fs::write(&saved, "later").unwrap();
                        std::fs::rename(saved, &changed).unwrap();
                    }
                    std::fs::write(fake.dir.join("state/release"), "").unwrap();
                    assert!(marker.exists(), "{case}");
                    changed
                };
                tokio::join!(routed.rename(&from, &to), replace)
            });
            assert!(result.is_err(), "{case}: {result:?}");
            if link {
                assert_eq!(std::fs::read(&original).unwrap(), b"first");
                assert_eq!(std::fs::read(&referent).unwrap(), b"untouched");
                assert_eq!(std::fs::read_link(&local).unwrap(), referent);
                continue;
            }
            if rewrite {
                let wanted = match case {
                    "coarse" => AttributeSource::StatC,
                    _ if cfg!(target_os = "macos") => AttributeSource::Bsd,
                    "printf" => AttributeSource::StatPrintf,
                    _ => AttributeSource::Find,
                };
                let name = RemoteName::parse(&from).unwrap();
                assert_eq!(routed.remote.probe(&name).unwrap().attributes, wanted, "{case}");
            }
            assert_eq!(std::fs::read(&changed).unwrap(), b"later");
            assert_eq!(std::fs::read(&local).unwrap(), b"first");
            if case == "new-login" {
                assert_eq!(std::fs::read(&original).unwrap(), b"first");
            }
        }
    }

    #[test]
    fn a_move_from_a_host_that_cannot_compare_keeps_both_names() {
        let fake = Fake::without("move-no-cmp", &["cmp"]);
        let session = fake.dir.join("state/testhost.connection");
        std::fs::write(session, "127.0.0.1 50000 127.0.0.1 22").unwrap();
        let ssh = FAKE_SSH.replace(
            r#"exec /bin/sh -c "$line""#,
            r#"tee -a "$FAKE_SSH_STATE/input" | /bin/sh -c "$line""#,
        );
        write_tool(&fake.dir.join("bin"), "ssh", &ssh);
        let original = fake.dir.join("home/source");
        std::fs::write(&original, "first").unwrap();
        let local = fake.dir.join("local");
        let routed = fake.routed();
        let from = PathBuf::from("/ssh:testhost:~/source");
        let err = fake.run(routed.rename(&from, &local)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        assert!(std::fs::read(fake.dir.join("state/input")).unwrap().is_empty());
        assert_eq!(std::fs::read(&local).unwrap(), b"first");
        assert_eq!(std::fs::read(&original).unwrap(), b"first");
    }

    #[test]
    fn a_move_without_an_exclusive_rename_unlinks_only_its_claim() {
        let fake = Fake::new("move-link-claim");
        let bin = fake.dir.join("bin");
        write_tool(
            &bin,
            "mv",
            r#"#!/bin/sh
PATH=/usr/bin:/bin
for arg do case $arg in --) break ;; -*T*) echo "mv: illegal option -- T" >&2; exit 64 ;; esac; done
exec mv "$@"
"#,
        );
        // After the move's own Perl step, another writer puts a new file at the source's name.
        write_tool(
            &bin,
            "perl",
            r#"#!/bin/sh
PATH=/usr/bin:/bin
perl "$@"; status=$?
replace=$(cat "$FAKE_SSH_STATE/replace" 2>/dev/null) || exit $status
for arg do
  if [ "$arg" = "$replace" ]; then
    rm -f -- "$FAKE_SSH_STATE/replace"
    printf replacement > "$replace.new" && mv -f -- "$replace.new" "$replace"
  fi
done
exit $status
"#,
        );
        let vfs: &dyn Vfs = &fake.vfs;
        let file = fake.dir.join("file");
        std::fs::write(&file, "first").unwrap();
        std::fs::write(
            fake.dir.join("state/replace"),
            file.as_os_str().as_encoded_bytes(),
        )
        .unwrap();
        fake.run(vfs.move_new(&fake.name("file"), &fake.name("moved")))
            .unwrap();
        let name = RemoteName::parse(&fake.name("file")).unwrap();
        assert!(!fake.vfs.probe(&name).unwrap().tools.mv_t);
        assert_eq!(std::fs::read(fake.dir.join("moved")).unwrap(), b"first");
        assert_eq!(std::fs::read(&file).unwrap(), b"replacement");

        let link = fake.dir.join("link");
        std::os::unix::fs::symlink("missing/target", &link).unwrap();
        #[cfg(target_os = "linux")]
        std::fs::hard_link(&link, fake.dir.join("alias")).unwrap();
        fake.run(vfs.move_new(&fake.name("link"), &fake.name("moved-link")))
            .unwrap();
        let moved = fake.dir.join("moved-link");
        assert_eq!(std::fs::read_link(&moved).unwrap(), Path::new("missing/target"));
        assert!(std::fs::symlink_metadata(&link).is_err());
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt as _;
            let alias = std::fs::symlink_metadata(fake.dir.join("alias")).unwrap();
            assert_eq!(std::fs::symlink_metadata(&moved).unwrap().ino(), alias.ino());
        }
        let claims = std::fs::read_dir(&fake.dir)
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".ned-move")
            })
            .count();
        assert_eq!(claims, 0);
    }

    fn within<T>(fake: &Fake, work: impl Future<Output = T>) -> Option<T> {
        fake.run(async { tokio::time::timeout(Duration::from_secs(10), work).await.ok() })
    }

    #[test]
    fn a_large_copy_and_move_cross_hosts_including_the_last_partial_block() {
        use std::io::{Seek as _, Write as _};

        let fake = Fake::new("large-transfer");
        std::fs::write(
            fake.dir.join("state/testhost.connection"),
            "127.0.0.1 50000 127.0.0.1 22",
        )
        .unwrap();
        let routed = fake.routed();
        let source = fake.dir.join("large");
        let remote = fake.name("remote");
        let result = fake.dir.join("result");
        let mut file = std::fs::File::create(&source).unwrap();
        file.write_all(b"start").unwrap();
        file.seek(std::io::SeekFrom::Start(64 << 20)).unwrap();
        file.write_all(b"end").unwrap();
        drop(file);
        let copied = fake
            .run(routed.copy(&source, &remote, CopyOpts::default()))
            .unwrap();
        assert_eq!(copied, (64 << 20) + 3);
        fake.run(routed.move_new(&remote, &result)).unwrap();
        assert!(!fake.dir.join("remote").exists());
        let open = |p: &Path| std::fs::File::open(p).unwrap();
        assert!(crate::fs::ops::same_contents(open(&source), open(&result)).unwrap());
    }

    #[test]
    fn a_local_upload_reads_one_file_even_when_the_name_is_temporarily_replaced() {
        use std::io::{Seek as _, Write as _};

        let fake = Fake::new("upload-replaced");
        let source = fake.dir.join("source");
        std::fs::File::create(&source)
            .unwrap()
            .set_len(TRANSFER_CHUNK + 1)
            .unwrap();
        let mut replacement = std::fs::File::create(fake.dir.join("other")).unwrap();
        replacement
            .seek(std::io::SeekFrom::Start(TRANSFER_CHUNK))
            .unwrap();
        replacement.write_all(b"x").unwrap();
        drop(replacement);
        // Swap the local name after the first upload readback, then restore
        // it before the final source check. Keep the bytes sent to the host.
        write_tool(
            &fake.dir.join("bin"),
            "dd",
            r#"#!/bin/sh
PATH=/usr/bin:/bin
dd "$@" || exit 1
dir=$FAKE_SSH_STATE/..
case "$1" in
  if=*/.ned-move.*/new)
    if [ -f "$dir/other" ]; then
      mv "$dir/source" "$dir/held" && mv "$dir/other" "$dir/source"
    else
      mv "$dir/source" "$dir/other" && mv "$dir/held" "$dir/source" && cp "${1#if=}" "$dir/sent"
    fi ;;
esac
"#,
        );
        let result = fake.run(fake.routed().copy(&source, &fake.name("to"), CopyOpts::default()));
        let open = |p: &Path| std::fs::File::open(p).unwrap();
        assert!(crate::fs::ops::same_contents(open(&source), open(&fake.dir.join("sent"))).unwrap());
        // A file system that records the renames in ctime also rejects publication.
        match result {
            Ok(_) => {
                assert!(crate::fs::ops::same_contents(open(&source), open(&fake.dir.join("to"))).unwrap())
            }
            Err(err) => {
                assert!(err.to_string().contains("source changed"), "{err}");
                assert!(!fake.dir.join("to").exists());
            }
        }
    }

    #[test]
    fn a_remote_rewrite_with_the_same_mtime_cannot_replace_the_destination() {
        let fake = Fake::new("copy-during-rewrite");
        let source = fake.dir.join("source");
        let to = fake.dir.join("destination");
        std::fs::File::create(&source)
            .unwrap()
            .set_len(TRANSFER_CHUNK + 1)
            .unwrap();
        std::fs::write(&to, b"keep").unwrap();
        write_tool(
            &fake.dir.join("bin"),
            "dd",
            r#"#!/bin/sh
PATH=/usr/bin:/bin
dd "$@" || exit 1
case "$1" in
  if=*/.ned-move.*/new)
    file=$FAKE_SSH_STATE/../source
    touch -r "$file" "$HOME/time"
    printf x | dd of="$file" conv=notrunc
    touch -r "$HOME/time" "$file" ;;
esac
"#,
        );
        let opts = CopyOpts {
            overwrite: true,
            ..CopyOpts::default()
        };
        let err = fake
            .run(fake.routed().copy(&fake.name("source"), &to, opts))
            .unwrap_err();
        assert!(err.to_string().contains("source changed"), "{err}");
        assert_eq!(std::fs::read(to).unwrap(), b"keep");
    }

    #[test]
    fn failed_snapshot_cleanup_does_not_fail_a_completed_move() {
        let fake = Fake::new("move-leftover");
        std::fs::write(
            fake.dir.join("state/testhost.connection"),
            "127.0.0.1 50000 127.0.0.1 22",
        )
        .unwrap();
        let source = fake.dir.join("source");
        let to = fake.dir.join("destination");
        std::fs::File::create(&source)
            .unwrap()
            .set_len(TRANSFER_CHUNK + 1)
            .unwrap();
        write_tool(
            &fake.dir.join("bin"),
            "rm",
            r#"#!/bin/sh
case "$3" in
  */.ned-move.*/new) : > "$HOME/leftover"; exit 1 ;;
esac
PATH=/usr/bin:/bin exec rm "$@"
"#,
        );
        fake.run(fake.routed().move_new(&fake.name("source"), &to))
            .unwrap();
        assert!(fake.dir.join("home/leftover").exists());
        assert!(!source.exists());
        assert_eq!(std::fs::metadata(to).unwrap().len(), TRANSFER_CHUNK + 1);
    }

    #[test]
    fn a_stalled_transfer_between_hosts_ends_with_its_cancellation() {
        let fake = Fake::new("stalled-transfer");
        std::fs::write(
            fake.dir.join("state/testhost.connection"),
            "127.0.0.1 50000 127.0.0.1 22",
        )
        .unwrap();
        std::fs::write(fake.dir.join("source"), "text").unwrap();
        write_tool(
            &fake.dir.join("bin"),
            "head",
            r#"#!/bin/sh
case "$4" in
  */source)
    : > "$HOME/reading"
    while [ -d "$HOME" ] && [ ! -f "$HOME/release" ]; do sleep 0.01; done ;;
esac
PATH=/usr/bin:/bin exec head "$@"
"#,
        );
        let routed = fake.routed();
        let (from, to) = (fake.name("source"), fake.dir.join("down"));
        let reading = fake.dir.join("home/reading");
        for (moves, overwrite) in [(false, false), (true, false), (false, true)] {
            if overwrite {
                std::fs::write(&to, "original").unwrap();
            }
            let stop = CancelToken::detached();
            let transfer = async {
                if moves {
                    routed
                        .move_cancellable(&from, &to, overwrite, stop.clone())
                        .await
                        .map(drop)
                } else {
                    let opts = CopyOpts {
                        overwrite,
                        ..CopyOpts::default()
                    };
                    routed
                        .copy_cancellable(&from, &to, opts, stop.clone())
                        .await
                        .map(drop)
                }
            };
            let cancel = async {
                while !reading.exists() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                stop.cancel();
            };
            let ended = within(&fake, async { tokio::join!(transfer, cancel).0 });
            let err = ended.expect("the transfer ends").unwrap_err();
            assert_eq!(
                err.kind(),
                io::ErrorKind::Interrupted,
                "move {moves}, overwrite {overwrite}"
            );
            if overwrite {
                assert_eq!(std::fs::read(&to).unwrap(), b"original");
                std::fs::remove_file(&to).unwrap();
            } else {
                assert!(!to.exists());
            }
            assert_eq!(std::fs::read(fake.dir.join("source")).unwrap(), b"text");
            std::fs::remove_file(&reading).unwrap();
        }
        std::fs::write(fake.dir.join("home/release"), "").unwrap();
    }

    #[test]
    fn a_remote_copy_over_a_link_leaves_its_target_alone() {
        for gnu in [true, false] {
            let fake = Fake::new("copy-over-remote-link");
            if !gnu {
                // BSD's cp copies the contents of a directory whose name ends with a slash.
                write_tool(
                    &fake.dir.join("bin"),
                    "cp",
                    r#"#!/bin/sh
PATH=/usr/bin:/bin
case $1 in -*T*) echo "cp: illegal option" >&2; exit 64;; esac
case $3 in */) exec cp "$1T" "$2" "$3" "$4";; esac
exec cp "$@"
"#,
                );
            }
            let outside = fake.dir.join("outside");
            std::fs::write(&outside, "valuable").unwrap();
            for folder in ["src/sub", "out/src/sub", "single"] {
                std::fs::create_dir_all(fake.dir.join(folder)).unwrap();
            }
            for name in ["src/x", "src/sub/y z"] {
                std::fs::write(fake.dir.join(name), "new").unwrap();
            }
            let links = [
                "out/src/x",
                "out/src/sub/y z",
                "single/same",
                "single/up",
                "single/down",
            ];
            for link in links {
                std::os::unix::fs::symlink(&outside, fake.dir.join(link)).unwrap();
            }
            let options = CopyOpts {
                overwrite: true,
                recursive: true,
                preserve: true,
            };
            let routed = fake.routed();
            for (from, to) in [
                (fake.name("src"), fake.name("out/src")),
                (fake.name("src/x"), fake.name("single/same")),
                (fake.dir.join("src/x"), fake.name("single/up")),
                (fake.name("src/x"), fake.dir.join("single/down")),
            ] {
                fake.run(routed.copy(&from, &to, options)).unwrap();
                assert_eq!(
                    std::fs::read(&outside).unwrap(),
                    b"valuable",
                    "gnu {gnu}: {} to {}",
                    from.display(),
                    to.display()
                );
            }
            for link in links {
                let copied = fake.dir.join(link);
                assert!(!copied.is_symlink(), "gnu {gnu}: {link}");
                assert_eq!(std::fs::read(copied).unwrap(), b"new", "gnu {gnu}: {link}");
            }
            for (folder, count) in [("single", 3), ("out", 1), ("out/src", 2), ("out/src/sub", 1)] {
                assert_eq!(std::fs::read_dir(fake.dir.join(folder)).unwrap().count(), count);
            }
            std::fs::remove_dir_all(fake.dir.join("out/src/sub")).unwrap();
            std::fs::create_dir(fake.dir.join("elsewhere")).unwrap();
            std::os::unix::fs::symlink("../../elsewhere", fake.dir.join("out/src/sub")).unwrap();
            fake.run(routed.copy(&fake.name("src"), &fake.name("out/src"), options))
                .unwrap_err();
            assert_eq!(std::fs::read_dir(fake.dir.join("elsewhere")).unwrap().count(), 0);
        }
    }

    /// Level 4 simulates inode reuse without birth times.
    fn host_without(label: &str, hidden: usize) -> Fake {
        let fake = Fake::new(&format!("{label}-{hidden}"));
        let bin = fake.dir.join("bin");
        if hidden >= 1 {
            write_tool(
                &bin,
                "find",
                "#!/bin/sh\nfor arg do [ \"$arg\" != -printf ] || exit 1; done\nPATH=/usr/bin:/bin exec find \"$@\"\n",
            );
        }
        if hidden == 2 {
            write_tool(
                &bin,
                "stat",
                "#!/bin/sh\nfor arg do [ \"$arg\" != --printf ] || exit 1; done\nPATH=/usr/bin:/bin exec stat \"$@\"\n",
            );
        }
        if hidden == 3 {
            write_tool(&bin, "stat", "#!/bin/sh\nexit 1\n");
        }
        if hidden == 4 {
            write_tool(
                &bin,
                "stat",
                r#"#!/bin/sh
for arg do
  shift
  case $arg in
    *%i*%w|*%i*%FB) arg="${arg%%%i*}7${arg#*%i}"; arg="${arg% *} -";;
  esac
  set -- "$@" "$arg"
done
PATH=/usr/bin:/bin exec stat "$@"
"#,
            );
        }
        fake
    }

    fn private_entries(dir: &Path) -> usize {
        std::fs::read_dir(dir)
            .unwrap()
            .filter(|entry| {
                let name = entry.as_ref().unwrap().file_name();
                let name = name.to_string_lossy();
                name.starts_with(".ned-") || name.contains(".tmp.")
            })
            .count()
    }

    #[test]
    fn finishing_a_remote_directory_accepts_children_but_detects_a_new_directory() {
        for hidden in [0, 3] {
            let fake = host_without("finish-dir", hidden);
            let path = fake.name("home/output");
            let dir = fake.dir.join("home/output");
            let seen = fake.run(fake.vfs.create_private_dir(path.clone())).unwrap();
            let finish = || {
                fake.run(fake.vfs.finish_directory(
                    path.clone(),
                    seen.clone(),
                    "200001010000.00".into(),
                    0o750,
                ))
            };
            std::fs::write(dir.join("child"), "child").unwrap();
            finish().unwrap();
            let modified = || std::fs::metadata(&dir).unwrap().modified().unwrap();
            assert_eq!(crate::time::unix_seconds(modified()), 946_684_800);
            assert_eq!(crate::test_tools::mode(&dir).unwrap(), Some(0o750));
            std::fs::rename(&dir, fake.dir.join("moved")).unwrap();
            std::fs::create_dir(&dir).unwrap();
            let before = modified();
            assert!(finish().is_err());
            assert_eq!(modified(), before);
        }
    }

    #[test]
    fn a_host_removes_only_the_entry_that_was_seen() {
        for hidden in 0..5 {
            let fake = host_without("seen", hidden);
            let knows_birth = hidden < 3 && std::fs::metadata(&fake.dir).unwrap().created().is_ok();
            let (place, aside) = (fake.dir.join("home/the place"), fake.dir.join("aside"));
            let outside = fake.dir.join("outside");
            std::fs::write(&outside, "outside").unwrap();
            let name = fake.name("home/the place");
            let see = || {
                fake.run(fake.vfs.entry_ids(vec![name.clone()]))
                    .unwrap()
                    .remove(0)
            };
            let remove = |seen: &EntryId| fake.run(fake.vfs.remove_entry(&name, seen, CancelToken::never()));
            assert_eq!(see().unwrap_err().kind(), io::ErrorKind::NotFound);
            for kind in [FileKind::File, FileKind::Dir, FileKind::Symlink] {
                let make = |text: &str| match kind {
                    FileKind::File => std::fs::write(&place, text).unwrap(),
                    FileKind::Dir => {
                        std::fs::create_dir(&place).unwrap();
                        std::fs::write(place.join("inside"), text).unwrap();
                    }
                    _ => std::os::unix::fs::symlink(&outside, &place).unwrap(),
                };
                make("old");
                let seen = see().unwrap();
                assert_eq!(seen.kind(), kind, "{hidden}");
                assert_eq!(see().unwrap(), seen, "{hidden}");
                let text = seen.host_text().unwrap();
                if hidden == 4 {
                    assert!(text.contains(":7 c"), "{text}");
                }
                let changed = text.split(' ').nth(2).is_some_and(|word| word.starts_with('c'));
                assert_eq!(changed, !knows_birth, "{hidden}: {text}");
                match kind {
                    FileKind::File => std::fs::write(&place, "more").unwrap(),
                    FileKind::Dir => std::fs::write(place.join("late"), "").unwrap(),
                    _ => {}
                }
                if knows_birth {
                    assert_eq!(see().unwrap(), seen, "a write leaves it the same");
                }

                std::fs::rename(&place, &aside).unwrap();
                assert_eq!(remove(&seen).unwrap_err().kind(), io::ErrorKind::NotFound);
                make("valuable");
                let refused = [remove(&seen), fake.run(fake.vfs.trash_entry(&name, &seen))];
                for refused in refused {
                    let err = refused.unwrap_err().to_string();
                    assert_eq!(err, super::super::vfs::REPLACED, "{hidden} {kind:?}");
                }
                assert!(std::fs::symlink_metadata(&place).is_ok());
                for part in ["info", "files"] {
                    let held = std::fs::read_dir(fake.dir.join("data/Trash").join(part)).unwrap();
                    assert_eq!(held.count(), 0, "{part}");
                }
                remove(&see().unwrap()).unwrap();
                assert!(std::fs::symlink_metadata(&place).is_err());

                make("trashed");
                fake.run(fake.vfs.trash(&name)).unwrap();
                assert!(std::fs::symlink_metadata(&place).is_err());
                assert!(std::fs::symlink_metadata(fake.dir.join("data/Trash/files/the place")).is_ok());
                std::fs::remove_dir_all(fake.dir.join("data")).unwrap();
                super::super::ops::remove(&aside, RemoveOpts { recursive: true }).unwrap();
            }
            assert_eq!(std::fs::read(&outside).unwrap(), b"outside");
            std::fs::write(&place, "x").unwrap();
            let local = super::super::local::entry_id(&place).unwrap();
            assert!(remove(&local).is_err() && place.exists());
        }
    }

    fn copying_host(label: &str, gnu: bool) -> Fake {
        let fake = Fake::new(label);
        let refused = if gnu { "none" } else { "-*T*" };
        for tool in ["cp", "mv"] {
            write_tool(
                &fake.dir.join("bin"),
                tool,
                &format!(
                    r#"#!/bin/sh
PATH=/usr/bin:/bin
tool=${{0##*/}}
case $1 in {refused}) echo "$tool: illegal option" >&2; exit 64;; esac
if [ "$tool" = cp ] && [ -f "$HOME/full" ]; then
  cp "$@"; echo "cp: error writing: No space left on device" >&2; exit 1
fi
# Only GNU tools need the BSD forms translated.
if "$tool" --version >/dev/null 2>&1; then
  if [ "$tool$1" = mv-fh ]; then shift; exec mv -fT "$@"; fi
  case $tool$1$3 in cp-R*/) exec cp "$1T" "$2" "$3" "$4";; esac
fi
exec "$tool" "$@"
"#
                ),
            );
        }
        fake.run(fake.vfs.stat(&fake.name("home"))).unwrap();
        fake
    }

    const REPLACE: CopyOpts = CopyOpts {
        overwrite: true,
        recursive: true,
        preserve: true,
    };

    #[test]
    fn a_remote_merge_cannot_overwrite_its_source_tree() {
        let fake = Fake::new("merge-ancestor");
        let source = fake.dir.join("root/notes");
        std::fs::create_dir_all(source.join("notes")).unwrap();
        std::fs::write(source.join("draft"), b"only copy").unwrap();
        std::fs::write(source.join("notes/draft"), b"nested").unwrap();
        for to in ["root", "root/notes", "root/notes/notes"] {
            fake.run(fake.vfs.copy(&fake.name("root/notes"), &fake.name(to), REPLACE))
                .unwrap_err();
            assert_eq!(std::fs::read(source.join("draft")).unwrap(), b"only copy");
            assert_eq!(std::fs::read(source.join("notes/draft")).unwrap(), b"nested");
            assert!(!source.join("notes/notes").exists());
        }
    }

    #[test]
    fn a_failed_copy_on_a_host_keeps_what_it_would_replace() {
        for gnu in [true, false] {
            let fake = copying_host("copy-full", gnu);
            let outside = fake.dir.join("outside");
            std::fs::write(&outside, "valuable").unwrap();
            for folder in ["src/sub", "out/src/sub"] {
                std::fs::create_dir_all(fake.dir.join(folder)).unwrap();
            }
            for name in ["src/link", "src/file", "src/sub/link"] {
                std::fs::write(fake.dir.join(name), "new").unwrap();
            }
            for link in ["out/src/link", "out/src/sub/link"] {
                std::os::unix::fs::symlink(&outside, fake.dir.join(link)).unwrap();
            }
            std::fs::write(fake.dir.join("out/src/file"), "old").unwrap();
            let copies = [("src", "out/src"), ("src/file", "out/src/file")];
            std::fs::write(fake.dir.join("home/full"), "").unwrap();
            for (from, to) in copies {
                let err = fake
                    .run(fake.vfs.copy(&fake.name(from), &fake.name(to), REPLACE))
                    .unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::StorageFull, "gnu {gnu}: {err}");
                for link in ["out/src/link", "out/src/sub/link"] {
                    assert_eq!(std::fs::read_link(fake.dir.join(link)).unwrap(), outside);
                }
                assert_eq!(std::fs::read(fake.dir.join("out/src/file")).unwrap(), b"old");
                for folder in ["out", "out/src", "out/src/sub"] {
                    assert_eq!(private_entries(&fake.dir.join(folder)), 0, "{folder}");
                }
            }
            std::fs::remove_file(fake.dir.join("home/full")).unwrap();
            for (from, to) in copies {
                fake.run(fake.vfs.copy(&fake.name(from), &fake.name(to), REPLACE))
                    .unwrap();
            }
            for name in ["link", "file", "sub/link"] {
                let copied = fake.dir.join("out/src").join(name);
                assert!(!copied.is_symlink());
                assert_eq!(std::fs::read(copied).unwrap(), b"new", "gnu {gnu}: {name}");
            }
            assert_eq!(std::fs::read(&outside).unwrap(), b"valuable");
        }
    }

    #[test]
    fn a_cross_host_copy_and_move_carry_the_last_partial_block() {
        check_across(&Stat {
            kind: FileKind::File,
            len: 300 << 20,
            ..Stat::default()
        })
        .unwrap();
        let fake = Fake::new("transfer-blocks");
        std::fs::write(
            fake.dir.join("state/testhost.connection"),
            "127.0.0.1 50000 127.0.0.1 22",
        )
        .unwrap();
        let routed = fake.routed();
        let source = fake.dir.join("original");
        let remote = fake.name("remote");
        let local = fake.dir.join("returned");
        let mut data = vec![42; TRANSFER_CHUNK as usize];
        data.extend_from_slice(b"tail");
        std::fs::write(&source, &data).unwrap();
        assert_eq!(
            fake.run(routed.copy(&source, &remote, REPLACE)).unwrap(),
            data.len() as u64
        );
        fake.run(routed.move_new(&remote, &local)).unwrap();
        assert_eq!(std::fs::read(&local).unwrap(), data);
        assert!(source.exists());
        assert!(!fake.dir.join("remote").exists());
        assert_eq!(private_entries(&fake.dir), 0);
    }

    #[test]
    fn a_cross_host_copy_keeps_the_initial_length_when_the_source_grows() {
        let fake = Fake::new("copy-growing");
        std::fs::write(
            fake.dir.join("state/testhost.connection"),
            "127.0.0.1 50000 127.0.0.1 22",
        )
        .unwrap();
        let routed = fake.routed();
        let source = fake.dir.join("source");
        let data = vec![42; TRANSFER_CHUNK as usize + 1];
        // Append after the first download block or upload readback.
        write_tool(
            &fake.dir.join("bin"),
            "dd",
            r#"#!/bin/sh
PATH=/usr/bin:/bin
dd "$@" || exit 1
case "$*" in
  *"/.ned-move."*"/new "*"skip=0 "*) printf x >> "$FAKE_SSH_STATE/../source" ;;
esac
"#,
        );
        for (from, to, name) in [
            (fake.name("source"), fake.dir.join("download"), "download"),
            (source.clone(), fake.name("upload"), "upload"),
        ] {
            std::fs::write(&source, &data).unwrap();
            let copied = fake
                .run(routed.copy_cancellable(&from, &to, CopyOpts::default(), CancelToken::never()))
                .unwrap();
            assert!(copied.source_grew);
            assert_eq!(copied.bytes, data.len() as u64);
            assert_eq!(std::fs::metadata(&source).unwrap().len(), copied.bytes + 1);
            assert_eq!(std::fs::read(fake.dir.join(name)).unwrap(), data);
        }
        // Both spellings name the same live file.
        let alias = fake.name("source");
        for (from, to) in [(&alias, &source), (&source, &alias)] {
            std::fs::write(&source, &data).unwrap();
            let err = fake.run(routed.copy(from, to, REPLACE)).unwrap_err();
            assert!(err.to_string().contains("source changed"), "{err}");
            assert_eq!(std::fs::metadata(&source).unwrap().len(), data.len() as u64 + 1);
        }
        let moved = fake.dir.join("moved");
        let err = fake
            .run(routed.move_new(&fake.name("source"), &moved))
            .unwrap_err();
        assert!(err.to_string().contains("source changed"), "{err}");
        assert!(source.exists());
        assert!(!moved.exists());
    }

    #[test]
    fn an_upload_rejects_a_rewritten_and_extended_unread_tail() {
        let fake = Fake::new("upload-tail");
        let source = fake.dir.join("source");
        std::fs::File::create(&source)
            .unwrap()
            .set_len(TRANSFER_CHUNK + 1)
            .unwrap();
        write_tool(
            &fake.dir.join("bin"),
            "dd",
            r#"#!/bin/sh
PATH=/usr/bin:/bin
dd "$@" || exit 1
case "$*" in
  *"/.ned-move."*"/new "*"skip=0 "*)
    file=$FAKE_SSH_STATE/../source
    printf yz | dd of="$file" bs=1 seek=$(( $(wc -c < "$file") - 1 )) conv=notrunc ;;
esac
"#,
        );
        let err = fake
            .run(fake.routed().copy(&source, &fake.name("to"), CopyOpts::default()))
            .unwrap_err();
        assert!(err.to_string().contains("source changed"), "{err}");
        assert!(std::fs::read(&source).unwrap().ends_with(b"yz"));
        assert!(!fake.dir.join("to").exists());
        assert_eq!(private_entries(&fake.dir), 0);
    }

    #[test]
    fn a_copy_detects_a_rewrite_between_remote_blocks_even_with_the_same_mtime() {
        let fake = Fake::new("copy-rewrite");
        std::fs::write(
            fake.dir.join("state/testhost.connection"),
            "127.0.0.1 50000 127.0.0.1 22",
        )
        .unwrap();
        let local = fake.dir.join("local");
        let source = fake.dir.join("source");
        let size = TRANSFER_CHUNK as usize + 1;
        std::fs::write(&local, b"keep").unwrap();
        std::fs::write(&source, vec![1; size]).unwrap();
        std::fs::write(fake.dir.join("after"), vec![2; size]).unwrap();
        let time = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        super::super::ops::set_file_time(&source, time).unwrap();
        // Hold the first read's exit until the in-place rewrite is complete.
        write_tool(
            &fake.dir.join("bin"),
            "dd",
            r#"#!/bin/sh
PATH=/usr/bin:/bin
dd "$@" || exit 1
case "$*" in
  *"/.ned-move."*"/new "*"skip=0 "*)
    cd "$FAKE_SSH_STATE/.." || exit 1
    if [ ! -f stamp ]; then
      touch -r source stamp && cat after > source && touch -r stamp source || exit 1
    fi ;;
esac
"#,
        );
        let routed = fake.routed();
        let err = fake
            .run(routed.copy(&fake.name("source"), &local, REPLACE))
            .unwrap_err();
        assert!(err.to_string().contains("source changed"), "{err}");
        assert_eq!(std::fs::metadata(&source).unwrap().modified().unwrap(), time);
        assert_eq!(std::fs::read(&source).unwrap(), vec![2; size]);
        assert_eq!(std::fs::read(&local).unwrap(), b"keep");
        assert_eq!(private_entries(&fake.dir), 0);
    }

    #[test]
    fn a_host_without_sync_can_receive_a_large_copy_but_not_a_move() {
        let fake = Fake::without("copy-no-sync", &["perl -MIO::Handle"]);
        std::fs::write(
            fake.dir.join("state/testhost.connection"),
            "127.0.0.1 50000 127.0.0.1 22",
        )
        .unwrap();
        let routed = fake.routed();
        let local = fake.dir.join("source");
        let remote = fake.name("target");
        let target = fake.dir.join("target");
        let data = vec![42; TRANSFER_CHUNK as usize + 1];
        std::fs::write(&local, &data).unwrap();
        std::fs::write(&target, "old").unwrap();
        assert_eq!(
            fake.run(routed.rename(&local, &remote)).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
        assert_eq!(
            fake.run(routed.copy(&local, &remote, REPLACE)).unwrap(),
            data.len() as u64
        );
        assert_eq!(std::fs::read(&target).unwrap(), data);
        assert!(local.exists());
        assert_eq!(private_entries(&fake.dir), 0);
    }

    #[test]
    fn failure_to_remove_a_snapshot_does_not_undo_a_completed_move() {
        let fake = Fake::new("snapshot-cleanup");
        std::fs::write(
            fake.dir.join("state/testhost.connection"),
            "127.0.0.1 50000 127.0.0.1 22",
        )
        .unwrap();
        write_tool(
            &fake.dir.join("bin"),
            "rm",
            r#"#!/bin/sh
case "$*" in *"/.ned-move."*"/new") exit 1;; esac
PATH=/usr/bin:/bin exec rm "$@"
"#,
        );
        let routed = fake.routed();
        let source = fake.dir.join("source");
        let local = fake.dir.join("local");
        let data = vec![42; TRANSFER_CHUNK as usize + 1];
        std::fs::write(&source, &data).unwrap();
        fake.run(routed.move_new(&fake.name("source"), &local)).unwrap();
        assert!(!source.exists());
        assert_eq!(std::fs::read(&local).unwrap(), data);
        assert_eq!(private_entries(&fake.dir), 1);
    }

    #[test]
    fn an_upload_that_stalls_ends_with_its_cancellation() {
        let fake = Fake::new("stalled-upload");
        std::fs::write(
            fake.dir.join("state/testhost.connection"),
            "127.0.0.1 50000 127.0.0.1 22",
        )
        .unwrap();
        let (source, dest) = (fake.dir.join("source"), fake.dir.join("home/dest"));
        std::fs::write(&source, "text").unwrap();
        write_tool(
            &fake.dir.join("bin"),
            "cat",
            r#"#!/bin/sh
PATH=/usr/bin:/bin
if [ "$#" = 0 ]; then
  : > "$HOME/uploading"
  while [ -d "$HOME" ] && [ ! -f "$HOME/release" ]; do sleep 0.01; done
fi
exec cat "$@"
"#,
        );
        // With `home/busy` the folder of the upload cannot be removed.
        write_tool(
            &fake.dir.join("bin"),
            "rmdir",
            r#"#!/bin/sh
PATH=/usr/bin:/bin
if [ -f "$HOME/busy" ]; then echo "rmdir: Device or resource busy" >&2; exit 1; fi
exec rmdir "$@"
"#,
        );
        let routed = fake.routed();
        let (to, uploading) = (fake.name("home/dest"), fake.dir.join("home/uploading"));
        for (moves, replaces, busy) in [
            (true, false, false),
            (true, true, false),
            (true, true, true),
            (false, false, false),
            (false, true, false),
        ] {
            let _ = std::fs::remove_file(&dest);
            if replaces {
                std::fs::write(&dest, "old").unwrap();
            }
            if busy {
                std::fs::write(fake.dir.join("home/busy"), "").unwrap();
            }
            let stop = CancelToken::detached();
            let transfer = async {
                if moves {
                    let moved = routed.move_cancellable(&source, &to, replaces, stop.clone());
                    moved.await.map(drop)
                } else {
                    let opts = CopyOpts {
                        overwrite: replaces,
                        ..REPLACE
                    };
                    let copied = routed.copy_cancellable(&source, &to, opts, stop.clone());
                    copied.await.map(drop)
                }
            };
            let cancel = async {
                while !uploading.exists() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                stop.cancel();
            };
            let ended = within(&fake, async { tokio::join!(transfer, cancel).0 });
            let err = ended.expect("the transfer ends").unwrap_err();
            let case = format!("moves {moves}, replaces {replaces}, busy {busy}: {err}");
            assert_eq!(std::fs::read(&source).unwrap(), b"text", "{case}");
            assert_eq!(dest.exists(), replaces, "{case}");
            assert!(!replaces || std::fs::read(&dest).unwrap() == b"old", "{case}");
            std::fs::remove_file(&uploading).unwrap();
            if busy {
                // Callers ignore Interrupted, so it would hide the path left behind.
                assert_ne!(err.kind(), io::ErrorKind::Interrupted, "{case}");
                let place = format!("Could not remove {}/.ned-move.", fake.name("home").display());
                assert!(err.to_string().contains(&place), "{case}");
                std::fs::remove_file(fake.dir.join("home/busy")).unwrap();
                continue;
            }
            assert_eq!(err.kind(), io::ErrorKind::Interrupted, "{case}");
            if moves {
                assert_eq!(private_entries(&fake.dir.join("home")), 0, "{case}");
            }
        }
        std::fs::write(fake.dir.join("home/release"), "").unwrap();
        fake.run(routed.move_cancellable(&source, &to, true, CancelToken::detached()))
            .unwrap();
        assert!(!source.exists());
        assert_eq!(std::fs::read(&dest).unwrap(), b"text");
    }

    async fn claim_live_directory(vfs: &SshVfs, path: &Path) -> io::Result<()> {
        let target = vfs.shared.target(path)?;
        target
            .output(r#"mkdir -m 700 -- "$1""#, None, &[], None, None)
            .await
            .map(drop)
    }

    /// The live test reads the first small file under `NED_SSH_LIVE` and creates and removes
    /// the entire `scratch-ssh` subdirectory there.
    #[test]
    #[ignore = "needs a real host: NED_SSH_LIVE=/ssh:USER@HOST:DIR"]
    fn a_real_host_lists_reads_and_changes_files() {
        let Some(live) = std::env::var_os("NED_SSH_LIVE") else {
            return;
        };
        let dir = PathBuf::from(live);
        let sockets = std::env::var_os("NED_SSH_LIVE_SOCKETS").map_or_else(|| scratch("live"), PathBuf::from);
        let env: Vec<(OsString, OsString)> = std::env::vars_os()
            .filter(|(k, _)| k != "SSH_ASKPASS" && k != "DISPLAY" && k != "WAYLAND_DISPLAY")
            .collect();
        let vfs = SshVfs::new(SshConfig {
            rt: test_runtime().handle().clone(),
            env: Arc::new(move || env.clone()),
            control_dir: sockets,
            events: Arc::new(|event| eprintln!("{event:?}")),
        });
        fn run<T>(f: impl Future<Output = T>) -> T {
            test_runtime().block_on(f)
        }
        let probe = run(vfs
            .connection(&RemoteName::parse(&dir).expect("a remote name"))
            .open())
        .expect("the connection opens");
        eprintln!("{probe:?}");
        let entries = run(vfs.list_dir(&dir)).expect("a listing");
        assert!(!entries.is_empty(), "{} lists nothing", dir.display());
        for entry in &entries {
            eprintln!(
                "{:?} {:?} {} {:?}",
                entry.name, entry.stat.kind, entry.stat.len, entry.link_target
            );
        }
        if let Some(file) = entries
            .iter()
            .find(|e| e.stat.kind == FileKind::File && e.stat.len < 1 << 20)
        {
            let path = dir.join(&file.name);
            let bytes = run(vfs.read(&path)).expect("a read");
            assert_eq!(u64::try_from(bytes.len()).ok(), Some(file.stat.len));
            assert_eq!(run(vfs.stat(&path)).expect("a stat").len, file.stat.len);
        }
        let scratch = dir.join("scratch-ssh");
        run(claim_live_directory(&vfs, &scratch)).expect("an unused scratch directory");
        let a = scratch.join("a b.txt");
        let text = Bytes::from_static(b"it's 100%\nnew\n");
        let len = u64::try_from(text.len()).expect("a length");
        let saved = run(vfs.save(&a, text.clone(), &SaveRequest::default())).expect("a save");
        assert_eq!(saved.stat.len, len);
        assert_eq!(run(vfs.read_at(&a, 5, 4)).expect("a part"), "100%");
        let b = scratch.join("new\nline");
        run(vfs.rename(&a, &b)).expect("a rename");
        run(vfs.symlink(Path::new("new\nline"), &scratch.join("link"))).expect("a link");
        let copied = run(vfs.copy(&b, &a, CopyOpts::default())).expect("a copy");
        assert_eq!(copied, len);
        let listed = run(vfs.list_dir(&scratch)).expect("the scratch listing");
        let names: Vec<_> = listed.iter().map(|e| e.name.clone()).collect();
        assert_eq!(names, ["a b.txt", "link", "new\nline"].map(OsString::from));
        assert_eq!(listed[1].link_target, Some(PathBuf::from("new\nline")));
        let real = run(vfs.canonicalize(&scratch.join("link"))).expect("a real path");
        assert!(
            real.to_string_lossy().ends_with("/scratch-ssh/new\nline"),
            "{}",
            real.display()
        );
        run(vfs.remove(&scratch, RemoveOpts { recursive: true })).expect("the scratch directory removed");
        assert_eq!(
            run(vfs.stat(&scratch)).map_err(|e| e.kind()).err(),
            Some(io::ErrorKind::NotFound)
        );
        for conn in vfs.connections() {
            run(vfs.forget(conn.key())).expect("the master closes");
        }
    }

    static FAKE_PROGRAM: Program = Program {
        argv: |hop, line| {
            [
                "/bin/sh",
                "-c",
                "echo \"run $1\" >> \"$FAKE_SSH_LOG\"; exec /bin/sh -c \"$2\"",
                "fakeprog",
                hop.host(),
                line,
            ]
            .map(OsString::from)
            .to_vec()
        },
        env: &[("FAKE_PROGRAM", "1")],
        hosts: || async { Ok(vec!["box".to_owned()]) }.boxed(),
    };

    #[test]
    fn polling_a_stopped_distribution_waits_for_the_next_visit() {
        register_method(Method {
            name: "pollprog",
            reach: Reach::Program(&FAKE_PROGRAM),
            default_user: None,
        });
        let fake = Fake::new("distro-poll");
        let file = Path::new("/pollprog:box:~/file");
        std::fs::write(fake.dir.join("home/file"), "data").unwrap();
        let conn = fake.vfs.connection(&RemoteName::parse(file).unwrap());
        fake.run(fake.vfs.stat(file)).unwrap();
        let runs = fake.log();
        fake.run(poll_files(fake.vfs.stat(file))).unwrap();
        conn.relays.end_idle();
        fake.run(poll_files(async {
            assert!(conn.stat_paths(|home| vec![home.join("file")]).await.is_err());
            assert!(conn.probe().is_none());
            assert!(fake.vfs.read(file).await.is_err());
        }));
        assert_eq!(fake.log(), runs);
        assert_eq!(fake.run(fake.vfs.read(file)).unwrap(), "data");
    }

    #[test]
    fn a_restarted_distribution_reprobes_before_its_first_listing() {
        register_method(Method {
            name: "fakeprog",
            reach: Reach::Program(&FAKE_PROGRAM),
            default_user: None,
        });
        let fake = Fake::new("distro-restart");
        let bin = fake.dir.join("bin");
        write_tool(
            &bin,
            "readlink",
            r#"#!/bin/sh
if [ "$1" = /proc/self/ns/pid ]; then cat "$FAKE_SSH_STATE/pidns"; else PATH=/usr/bin:/bin exec readlink "$@"; fi
"#,
        );
        let session = fake.dir.join("state/pidns");
        std::fs::write(&session, "pid:[101]").unwrap();
        std::fs::write(fake.dir.join("home/file"), "four").unwrap();
        let home = Path::new("/fakeprog:box:~/");
        let conn = fake.vfs.connection(&RemoteName::parse(home).unwrap());
        fake.run(fake.vfs.list_dir(home)).unwrap();
        assert_ne!(conn.probe().unwrap().attributes, AttributeSource::Ls);
        conn.relays.end_idle();
        let next = fake.change_home();
        std::fs::write(next.join("other"), "hello").unwrap();
        std::fs::write(session, "pid:[202]").unwrap();
        for tool in ["find", "stat"] {
            write_tool(&bin, tool, "#!/bin/sh\nexit 1\n");
        }
        let entries = fake.run(fake.vfs.list_dir(home)).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "other");
        assert_eq!(entries[0].stat.len, 5);
        assert_eq!(conn.probe().unwrap().attributes, AttributeSource::Ls);
    }

    /// BusyBox `head -c N` can read past N through stdio and discard the excess from a pipe.
    const READING_AHEAD_HEAD: &str = r##"#!/bin/sh
if [ "$#" -ne 2 ] || [ "$1" != -c ]; then PATH=/usr/bin:/bin exec head "$@"; fi
f=$(mktemp) || exit 1
while [ $(($(wc -c < "$f"))) -lt "$2" ]; do
  before=$(($(wc -c < "$f")))
  dd bs=65536 count=1 2>/dev/null >> "$f"
  [ $(($(wc -c < "$f"))) -gt "$before" ] || break
done
PATH=/usr/bin:/bin head -c "$2" "$f"
rm -f "$f"
"##;

    #[test]
    fn a_relay_takes_input_from_a_head_that_reads_ahead() {
        register_method(Method {
            name: "aheadprog",
            reach: Reach::Program(&FAKE_PROGRAM),
            default_user: None,
        });
        let fake = Fake::new("ahead");
        write_tool(&fake.dir.join("bin"), "head", READING_AHEAD_HEAD);
        let at = |local: &str| PathBuf::from(format!("/aheadprog:box:{}", fake.dir.join(local).display()));
        let vfs: &dyn Vfs = &fake.vfs;
        // A relay that loses the input waits for it forever: each run has a deadline here.
        fn bounded<T>(fake: &Fake, f: impl Future<Output = T>) -> T {
            fake.run(async { tokio::time::timeout(Duration::from_secs(20), f).await })
                .expect("the run answers")
        }
        for round in 0..3_u8 {
            let bytes = Bytes::from(vec![b'a' + round; 5000 + usize::from(round)]);
            bounded(&fake, vfs.save(&at("f"), bytes.clone(), &SaveRequest::default())).expect("a save");
            let read = bounded(&fake, vfs.read(&at("f")));
            assert_eq!(read.expect("a read"), bytes, "round {round}");
        }
        let conn = fake.vfs.connection(&RemoteName::parse(&at("f")).expect("a name"));
        assert!(!conn.relays.refused(), "the relays served every run");
    }
}
