// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Remote jobs announce their process group before `exec` so signals reach their children too.
//! Over SSH the shell keeps the session leader's PID across `exec`.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::Path;
use std::time::Duration;

use crate::fs::vfs::Bytes;

use crate::fs::ssh::{Connection, Reach, SENTINEL, SshCommand, method};
use crate::remote::host::HostInfo;
use crate::remote::relay::{Abort, Pieces, Streamed};

pub const SHELLS: &[&str] = &[
    "sh", "bash", "zsh", "fish", "dash", "ksh", "mksh", "tcsh", "csh", "nu", "elvish", "xonsh",
];

/// Undo the prologue's `LC_ALL=C` unless the job sets `LC_ALL` itself.
const LOCALE: &str = "unset LC_ALL; [ -n \"$LANG\" ] || [ -z \"$1\" ] || { LANG=$1; export LANG; }; shift; ";

const ANNOUNCE: &str = "printf '%s\\n' \"$$\"; exec \"$@\"";

/// Under sudo or in a container the shell need not lead its group, so ask `ps`.
const ANNOUNCE_GROUP: &str = concat!(
    "g=$(ps -o pgid= -p \"$$\" 2>/dev/null); g=${g##* }; ",
    "printf '%s\\n' \"${g:-$$}\"; exec \"$@\""
);

/// Limit how much output we hold back if the preamble never ends.
const PREAMBLE_LIMIT: usize = 64 << 10;

/// Call `host::ready` first. Batch SSH cannot prompt for a password.
pub fn command(
    conn: &Connection,
    info: &HostInfo,
    dir: &Path,
    argv: &[OsString],
    env: &[(OsString, OsString)],
    tty: bool,
) -> SshCommand {
    let (full, vars) = host_run(conn, info, argv, env);
    conn.command(&full, Some(dir), &vars, tty)
}

#[expect(clippy::too_many_arguments, reason = "a job's run and its output")]
pub async fn stream<P: Pieces>(
    conn: &Connection,
    info: &HostInfo,
    dir: &Path,
    argv: &[OsString],
    env: &[(OsString, OsString)],
    input: Option<Bytes>,
    merged: bool,
    abort: Abort,
    out: P,
) -> Streamed<P> {
    let (full, vars) = host_run(conn, info, argv, env);
    conn.stream(&full, Some(dir), &vars, input, merged, abort, out)
        .await
}

fn host_run(
    conn: &Connection,
    info: &HostInfo,
    argv: &[OsString],
    env: &[(OsString, OsString)],
) -> (Vec<OsString>, Vec<(OsString, OsString)>) {
    let own_locale = env.iter().any(|(name, _)| name == "LC_ALL");
    let wrapped = conn
        .key()
        .hops()
        .iter()
        .any(|hop| matches!(method(hop.method()).map(|m| m.reach), Some(Reach::Wrap(_))));
    let mut script = String::with_capacity(LOCALE.len() + ANNOUNCE_GROUP.len());
    if !own_locale {
        script.push_str(LOCALE);
    }
    script.push_str(if wrapped { ANNOUNCE_GROUP } else { ANNOUNCE });
    let mut full: Vec<OsString> = Vec::with_capacity(argv.len() + 5);
    full.extend(["/bin/sh", "-c", script.as_str(), "sh"].map(OsString::from));
    if !own_locale {
        full.push(OsString::from(info.locale.as_deref().unwrap_or_default()));
    }
    full.extend(argv.iter().cloned());
    let mut vars: Vec<(OsString, OsString)> = Vec::with_capacity(env.len() + 1);
    vars.push((OsString::from("PATH"), info.path.clone()));
    vars.extend(env.iter().cloned());
    (full, vars)
}

/// Skip the preamble for a direct WSL terminal. ConPTY strips the sentinel's control
/// bytes, which would leave the reader waiting.
pub fn wsl_terminal(
    conn: &Connection,
    info: &HostInfo,
    dir: &Path,
    argv: &[OsString],
    env: &[(OsString, OsString)],
) -> Option<SshCommand> {
    let hop = crate::remote::wsl::direct_hop(conn.key().hops())?;
    let own_locale = env.iter().any(|(name, _)| name == "LC_ALL");
    let mut inner: Vec<OsString> = vec![OsString::from("/usr/bin/env")];
    let assign = |name: &OsStr, value: &OsStr| {
        let mut pair = name.to_os_string();
        pair.push("=");
        pair.push(value);
        pair
    };
    inner.push(assign(OsStr::new("PATH"), &info.path));
    inner.extend(env.iter().map(|(name, value)| assign(name, value)));
    if !own_locale {
        let script = format!("{LOCALE}exec \"$@\"");
        inner.extend(["/bin/sh", "-c", script.as_str(), "sh"].map(OsString::from));
        inner.push(OsString::from(info.locale.as_deref().unwrap_or_default()));
    }
    inner.extend(argv.iter().cloned());
    let (program, args) = crate::remote::wsl::run_in(hop, dir, &inner);
    Some(SshCommand {
        program,
        args,
        env: vec![(OsString::from("WSL_UTF8"), OsString::from("1"))],
    })
}

pub fn login_shell() -> Vec<OsString> {
    ["/bin/sh", "-c", "exec \"${SHELL:-/bin/sh}\" -l"]
        .map(OsString::from)
        .into()
}

pub fn is_shell(program: &OsStr) -> bool {
    Path::new(program)
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| SHELLS.contains(&name))
}

/// Never reopen a closed connection to signal a group from the old session.
pub async fn signal_group(conn: &Connection, info: &HostInfo, group: u32, signal: &str) -> io::Result<()> {
    if group < 2 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let argv = [
        OsStr::new("/bin/sh"),
        OsStr::new("-c"),
        OsStr::new("kill -s \"$1\" -- \"-$2\" 2>/dev/null; exit 0"),
        OsStr::new("sh"),
        OsStr::new(signal),
        OsStr::new(&group.to_string()),
    ]
    .map(OsStr::to_os_string);
    conn.run_signal(&info.probe, &argv).await.map(drop)
}

/// Runs the signal steps on the host, polling there so a network round trip costs no grace time.
/// Returns true only when the original session reports that the group is gone.
pub async fn stop_group(
    conn: &Connection,
    info: &HostInfo,
    group: u32,
    steps: impl Iterator<Item = (&'static str, Duration)>,
) -> io::Result<bool> {
    if group < 2 || i32::try_from(group).is_err() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // dash accepts `--` after `-s 0` but treats it as a PID after `-0`.
    // A failed probe can mean permission denied. Confirm absence before reporting success.
    const STOP: &str = r#"
        group=-$1
        shift
        check_group() {
            kill -s 0 -- "$group" 2>/dev/null && return
            groups=$(ps -e -o pgid=) || exit 1
            for id in $groups; do
                [ "-$id" = "$group" ] && exit 1
            done
            exit 0
        }
        while [ "$#" -gt 0 ]; do
            check_group
            kill -s "$1" -- "$group" 2>/dev/null || { check_group; exit 1; }
            left=$2
            shift 2
            while [ "$left" -gt 0 ]; do
                check_group
                sleep 0.02 || break
                left=$((left-1))
            done
        done
        check_group
        exit 1
    "#;
    let mut argv = Vec::from(["/bin/sh", "-c", STOP, "sh"].map(OsString::from));
    argv.push(group.to_string().into());
    for (signal, wait) in steps {
        argv.push(signal.into());
        argv.push(wait.as_millis().div_ceil(20).to_string().into());
    }
    conn.run_signal(&info.probe, &argv).await
}

/// The login greeting, sentinel and group ID can each span multiple reads.
#[derive(Debug, Default)]
pub struct Preamble {
    held: Vec<u8>,
    done: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Fed {
    Held,
    Output {
        /// Reported once, when the preamble ends.
        group: Option<u32>,
        rest: Bytes,
    },
}

impl Preamble {
    pub fn new() -> Preamble {
        Preamble::default()
    }

    pub fn is_done(&self) -> bool {
        self.done
    }

    pub fn feed(&mut self, piece: Bytes) -> Fed {
        if self.done {
            return Fed::Output {
                group: None,
                rest: piece,
            };
        }
        self.held.extend_from_slice(&piece);
        let Some(at) = find(&self.held, SENTINEL) else {
            return self.give_up_past_limit();
        };
        let after = at + SENTINEL.len();
        let Some(newline) = self.held[after..].iter().position(|&b| b == b'\n') else {
            return self.give_up_past_limit();
        };
        // Preserve a nonnumeric line, which may explain a failed `cd` or `sudo`.
        let group = std::str::from_utf8(&self.held[after..after + newline])
            .ok()
            .and_then(|line| line.trim().parse::<u32>().ok());
        let from = if group.is_some() {
            after + newline + 1
        } else {
            after
        };
        let rest = Bytes::copy_from_slice(&self.held[from..]);
        self.held = Vec::new();
        self.done = true;
        // Group ids 0 and 1 are unsafe to signal. A group outside a container's namespace can appear as 0.
        Fed::Output {
            group: group.filter(|&group| group > 1),
            rest,
        }
    }

    /// Flush at EOF so a failed SSH login still shows its diagnostic.
    pub fn flush(&mut self) -> Bytes {
        self.done = true;
        let held = std::mem::take(&mut self.held);
        match find(&held, SENTINEL) {
            Some(at) => Bytes::copy_from_slice(&held[at + SENTINEL.len()..]),
            None => Bytes::from(held),
        }
    }

    fn give_up_past_limit(&mut self) -> Fed {
        if self.held.len() <= PREAMBLE_LIMIT {
            return Fed::Held;
        }
        Fed::Output {
            group: None,
            rest: self.flush(),
        }
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|window| window == needle)
}
