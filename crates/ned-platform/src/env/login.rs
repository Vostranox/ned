// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! GUI launches can lack the login shell's `PATH` and other profile settings.
//! Markers isolate `env -0` from rc file output. Values may contain newlines.

use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::time::Duration;

pub const TIMEOUT: Duration = Duration::from_secs(5);

const MARKER: &str = "__ned_login_environment_4f1c__";

/// Variables of the import's own shell, which describe it rather than the login: left out.
const SHELL_OWN: [&str; 4] = ["_", "SHLVL", "PWD", "OLDPWD"];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Launch {
    /// A nonempty `TERM` suggests a terminal or a shell in one started it with the login's environment.
    pub terminal: bool,
    /// On macOS, launchd is the parent for launches from the Dock, Finder or a LaunchAgent.
    pub by_init: bool,
}

impl Launch {
    pub fn current() -> Launch {
        Launch {
            terminal: std::env::var_os("TERM").is_some_and(|term| !term.is_empty()),
            by_init: parent_is_init(),
        }
    }
}

#[cfg(unix)]
fn parent_is_init() -> bool {
    std::os::unix::process::parent_id() == 1
}

#[cfg(not(unix))]
fn parent_is_init() -> bool {
    false
}

/// Windows processes inherit the user's environment without a login shell.
pub fn needs_import(launch: Launch) -> bool {
    if cfg!(windows) {
        false
    } else if cfg!(target_os = "macos") {
        !launch.terminal && launch.by_init
    } else {
        !launch.terminal
    }
}

fn script() -> String {
    format!("printf '%s' {MARKER}; env -0 && printf '%s' {MARKER}")
}

/// A separate session prevents an rc file reading the terminal from stopping the shell.
/// The timeout includes waiting for exit and kills the shell's process group.
pub async fn import(shell: &Path, timeout: Duration) -> io::Result<Vec<(OsString, OsString)>> {
    let shown = shell.display();
    let (exit, out) = tokio::time::timeout(timeout, imp::run(shell, &script()))
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "{shown} printed no environment within {} s",
                    timeout.as_secs_f32()
                ),
            )
        })??;
    parse(&out).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{shown} ended ({exit:?}) without printing its environment"),
        )
    })
}

#[cfg(unix)]
mod imp {
    use std::ffi::OsString;
    use std::io;
    use std::os::fd::OwnedFd;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use tokio::io::AsyncReadExt;
    use tokio::net::unix::pipe;

    use crate::proc::spawn::imp::Io;
    use crate::proc::{Child, PipeSetup, ProcessExit, Session, SpawnCommand, SpawnIo, Spawner, Stderr};

    /// How long the output is read after the shell exited: a daemon an rc file started may hold the pipe.
    const DRAIN_GRACE: Duration = Duration::from_millis(100);

    /// Dropping the future kills the shell's process group.
    pub(super) async fn run(shell: &Path, script: &str) -> io::Result<(ProcessExit, Vec<u8>)> {
        let cmd = SpawnCommand {
            program: shell.as_os_str().to_owned(),
            args: ["-l", "-i", "-c", script].map(OsString::from).into(),
            cwd: PathBuf::from("/"),
            env: std::env::vars_os().collect(),
            session: Session::New,
            raw_args: false,
        };
        let setup = PipeSetup {
            stdin: false,
            stdout: true,
            stderr: Stderr::Null,
            ..PipeSetup::default()
        };
        let mut child = Spawner::global()?.spawn(cmd, SpawnIo::Pipes(setup)).await?;
        let Some(Io::Pipes {
            stdout: Some(stdout), ..
        }) = child.take_io().map(|io| io.0)
        else {
            return Err(io::Error::other(
                "the login shell started without its output pipe",
            ));
        };
        output(&mut child, stdout).await
    }

    async fn output(child: &mut Child, stdout: OwnedFd) -> io::Result<(ProcessExit, Vec<u8>)> {
        let mut pipe = pipe::Receiver::from_owned_fd(stdout)?;
        let mut out = Vec::new();
        let exit = {
            let reading = pipe.read_to_end(&mut out);
            let waiting = child.wait();
            tokio::pin!(reading, waiting);
            tokio::select! {
                read = &mut reading => {
                    read?;
                    waiting.await?
                }
                exit = &mut waiting => {
                    let exit = exit?;
                    // The shell's output is already in the pipe, even if a descendant keeps it open.
                    let _ = tokio::time::timeout(DRAIN_GRACE, reading).await;
                    exit
                }
            }
        };
        Ok((exit, out))
    }
}

#[cfg(not(unix))]
mod imp {
    use std::io;
    use std::path::Path;

    use crate::proc::ProcessExit;

    pub(super) async fn run(_shell: &Path, _script: &str) -> io::Result<(ProcessExit, Vec<u8>)> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Windows has no login shell",
        ))
    }
}

pub fn parse(out: &[u8]) -> Option<Vec<(OsString, OsString)>> {
    let marker = MARKER.as_bytes();
    let start = out.windows(marker.len()).position(|w| w == marker)? + marker.len();
    let end = start + out[start..].windows(marker.len()).rposition(|w| w == marker)?;
    let vars = out[start..end]
        .split(|&b| b == 0)
        .filter_map(|entry| {
            let eq = entry.iter().position(|&b| b == b'=')?;
            let (name, value) = (&entry[..eq], &entry[eq + 1..]);
            (!name.is_empty() && !SHELL_OWN.iter().any(|own| own.as_bytes() == name))
                .then(|| (os_string(name), os_string(value)))
        })
        .collect();
    Some(vars)
}

#[cfg(unix)]
fn os_string(bytes: &[u8]) -> OsString {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::OsStr::from_bytes(bytes).to_owned()
}

#[cfg(not(unix))]
fn os_string(bytes: &[u8]) -> OsString {
    String::from_utf8_lossy(bytes).into_owned().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn printed(before: &str, vars: &[&str], after: &str) -> Vec<u8> {
        let mut out = before.as_bytes().to_vec();
        out.extend_from_slice(MARKER.as_bytes());
        for var in vars {
            out.extend_from_slice(var.as_bytes());
            out.push(0);
        }
        out.extend_from_slice(MARKER.as_bytes());
        out.extend_from_slice(after.as_bytes());
        out
    }

    fn pairs(vars: &[(OsString, OsString)]) -> Vec<(&str, &str)> {
        vars.iter()
            .map(|(n, v)| (n.to_str().expect("UTF-8"), v.to_str().expect("UTF-8")))
            .collect()
    }

    #[test]
    fn the_environment_is_read_between_the_markers() {
        let out = printed(
            "Welcome!\nfortune: a quote\n",
            &[
                "PATH=/opt/homebrew/bin:/usr/bin",
                "NOTE=two\nlines",
                "EQ=a=b",
                "_=/usr/bin/env",
                "SHLVL=2",
            ],
            "logout\n",
        );
        let vars = parse(&out).expect("both markers");
        assert_eq!(
            pairs(&vars),
            [
                ("PATH", "/opt/homebrew/bin:/usr/bin"),
                ("NOTE", "two\nlines"),
                ("EQ", "a=b")
            ]
        );
        assert_eq!(parse(b""), None, "empty output");
        assert_eq!(parse(b"PATH=/usr/bin\0"), None, "no markers");
        let partial = format!("{MARKER}PATH=/usr/bin\0");
        assert_eq!(parse(partial.as_bytes()), None, "no end marker");
    }

    #[cfg(unix)]
    mod stub {
        use std::path::PathBuf;
        use std::time::Instant;

        use super::super::*;

        fn stub_shell(name: &str, body: &str) -> PathBuf {
            let dir = std::env::temp_dir().join(format!("ned-login-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("a directory");
            let shell = dir.join("shell");
            let text = format!("#!/bin/sh\n{body}\nshift 3\n/bin/sh -c \"$1\"\necho 'logout: bye'\n");
            crate::test_tools::write_tool(&dir, "shell", &text);
            shell
        }

        fn import_of(shell: &Path, timeout: Duration) -> io::Result<Vec<(OsString, OsString)>> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime");
            rt.block_on(import(shell, timeout))
        }

        fn var<'a>(vars: &'a [(OsString, OsString)], name: &str) -> Option<&'a str> {
            vars.iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.to_str().expect("UTF-8"))
        }

        #[test]
        fn a_shell_that_hangs_is_given_up_on() {
            let shell = stub_shell("hang", "exec sleep 30");
            let started = Instant::now();
            let err = import_of(&shell, Duration::from_millis(300)).expect_err("no environment");
            assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{err}");
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "{:?}",
                started.elapsed()
            );
            let _ = std::fs::remove_dir_all(shell.parent().expect("its directory"));
        }

        #[test]
        fn a_login_shell_with_noisy_rc_files_gives_its_environment() {
            let shell = stub_shell(
                "noisy",
                "echo 'Last login: today'\necho 'rc: an error' >&2\n\
                 export NED_LOGIN_FLAGS=\"$1 $2 $3\"\nexport NED_LOGIN_PATH=/opt/homebrew/bin\n\
                 export NED_LOGIN_NOTE='two\nlines'",
            );
            let vars = import_of(&shell, TIMEOUT).expect("an environment");
            assert_eq!(
                var(&vars, "NED_LOGIN_FLAGS"),
                Some("-l -i -c"),
                "a login, interactive shell"
            );
            assert_eq!(var(&vars, "NED_LOGIN_PATH"), Some("/opt/homebrew/bin"));
            assert_eq!(var(&vars, "NED_LOGIN_NOTE"), Some("two\nlines"));
            assert_eq!(var(&vars, "_"), None, "the import's own shell is left out");
            assert!(var(&vars, "PATH").is_some(), "ned's own variables come through");
            let _ = std::fs::remove_dir_all(shell.parent().expect("its directory"));
        }
    }
}
