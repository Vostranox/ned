// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io;

use super::SpawnCommand;

pub fn uses_launch_services(program: &OsStr) -> bool {
    cfg!(target_os = "macos") && (program == "open" || program == "/usr/bin/open")
}

/// LaunchServices accepts empty values but has no argument to remove a variable.
pub fn macos_env_args(base: &[(OsString, OsString)], env: &[(OsString, OsString)]) -> Vec<OsString> {
    let original: HashMap<_, _> = base.iter().map(|(k, v)| (k.as_os_str(), v.as_os_str())).collect();
    let mut args = Vec::new();
    for (name, value) in env {
        if original.get(name.as_os_str()).copied() == Some(value.as_os_str()) {
            continue;
        }
        let mut assignment = name.clone();
        assignment.push("=");
        assignment.push(value);
        args.push("--env".into());
        args.push(assignment);
    }
    args
}

/// Bare `explorer` selects the target's association. Use a separate shell client for COM,
/// DDE, shell command lines and files carrying the mark of the web.
#[cfg(windows)]
pub async fn open_windows(
    rt: &tokio::runtime::Handle,
    mut cmd: SpawnCommand,
    target: &OsStr,
) -> io::Result<()> {
    use crate::fs::shell_windows::association;
    use windows_sys::Win32::Foundation::ERROR_ELEVATION_REQUIRED;

    let target = target.to_owned();
    rt.spawn_blocking(move || {
        if !(cmd.program.eq_ignore_ascii_case(OsStr::new(crate::url_opener())) && cmd.args.is_empty()) {
            cmd.args.push(target);
            return super::windows::start_application(&cmd);
        }
        let association = association(&target, &cmd.cwd)?;
        let Some((program, args)) = association.command else {
            return shell_open(&cmd, &association.target);
        };
        (cmd.program, cmd.args) = (program, args);
        // CreateProcess cannot ask for elevation, and an uninstalled program leaves its association
        // behind: the shell shows the consent prompt, or its own error and choice of another program.
        super::windows::start_application(&cmd).or_else(|err| {
            if err.raw_os_error() == i32::try_from(ERROR_ELEVATION_REQUIRED).ok()
                || err.kind() == io::ErrorKind::NotFound
            {
                shell_open(&cmd, &association.target)
            } else {
                Err(err)
            }
        })
    })
    .await
    .map_err(io::Error::other)?
}

pub const SHELL_OPEN: &str = "--shell-open";

/// ShellExecuteEx can create the handler in its caller's job and has no breakaway flag.
/// This requests breakaway for a short-lived client and waits only for the shell's handoff.
#[cfg(windows)]
fn shell_open(cmd: &SpawnCommand, target: &OsStr) -> io::Result<()> {
    use std::process::{Command, Stdio};
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    let mut helper = Command::new(crate::fs::privileged::helper_program()?);
    helper
        .arg(SHELL_OPEN)
        .arg(target)
        .arg(&cmd.cwd)
        .env_clear()
        .envs(cmd.env.iter().map(|(key, value)| (key, value)))
        .current_dir(crate::dirs::system_drive_root()?)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let status = super::windows::spawn_independent(&mut helper, CREATE_NO_WINDOW)?.wait()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(status.code().unwrap_or(1)))
    }
}

/// Runs the shell handler in the helper. The exit code carries the Win32 error.
pub fn shell_open_main(args: &[OsString]) -> i32 {
    #[cfg(windows)]
    if let [target, cwd] = args {
        return crate::fs::shell_windows::shell_open(target, std::path::Path::new(cwd))
            .map_or_else(|err| err.raw_os_error().unwrap_or(1), |()| 0);
    }
    let _ = args;
    1
}

/// A detached console program gets a hidden console. Leaving the editor job requires breakaway.
#[cfg(windows)]
pub async fn start_windows(rt: &tokio::runtime::Handle, cmd: SpawnCommand) -> io::Result<()> {
    rt.spawn_blocking(move || super::windows::start_hidden(&cmd))
        .await
        .map_err(io::Error::other)?
}

/// Wait for launch so a missing program or script interpreter is reported to the caller.
pub async fn start_detached(rt: &tokio::runtime::Handle, mut cmd: SpawnCommand) -> io::Result<()> {
    if cfg!(windows) {
        return start_windows(rt, cmd).await;
    }
    cmd.session = super::Session::New;
    let pipes = super::SpawnIo::Pipes(super::PipeSetup::default());
    super::Spawner::global()?.spawn(cmd, pipes).await?.disown();
    Ok(())
}

#[cfg(not(windows))]
pub async fn start_windows(_: &tokio::runtime::Handle, _: SpawnCommand) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(not(windows))]
pub async fn open_windows(_: &tokio::runtime::Handle, _: SpawnCommand, _: &OsStr) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn user_applications_outlive_editor_exit_and_termination() {
        use crate::proc::windows::wait_for_marker as wait;
        use std::path::Path;

        const TEST: &str = "proc::opener::tests::user_applications_outlive_editor_exit_and_termination";
        const ROLE: &str = "NED_TEST_OPENER_ROLE";
        let exe = std::env::current_exe().unwrap();
        if let Ok(role) = std::env::var(ROLE) {
            if role == "editor" {
                crate::proc::contain_editor().unwrap();
                let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
                for app in ["opener", "launcher"] {
                    let mut cmd = SpawnCommand {
                        program: exe.clone().into_os_string(),
                        args: vec!["--exact".into()],
                        cwd: std::env::current_dir().unwrap(),
                        env: std::env::vars_os().filter(|(name, _)| name != ROLE).collect(),
                        session: crate::proc::Session::New,
                        raw_args: false,
                    };
                    cmd.env.push((ROLE.into(), app.into()));
                    if app == "opener" {
                        rt.block_on(open_windows(rt.handle(), cmd, OsStr::new(TEST)))
                            .unwrap();
                    } else {
                        cmd.args.push(TEST.into());
                        rt.block_on(start_windows(rt.handle(), cmd)).unwrap();
                    }
                }
                wait(Path::new("quit"));
            } else {
                std::fs::write(format!("{role}.ready"), "").unwrap();
                wait(Path::new("save"));
                std::fs::write(format!("{role}.saved"), "").unwrap();
            }
            return;
        }
        let root = crate::test_tools::Scratch::new("opener-lifetime").unwrap();
        for action in ["quit", "kill"] {
            let dir = root.join(action);
            std::fs::create_dir(&dir).unwrap();
            let mut cmd = std::process::Command::new(&exe);
            cmd.args(["--exact", TEST]).current_dir(&dir).env(ROLE, "editor");
            let mut editor = ned_base::spawn_lock::spawn(&mut cmd).unwrap();
            wait(&dir.join("opener.ready"));
            wait(&dir.join("launcher.ready"));
            if action == "quit" {
                std::fs::write(dir.join("quit"), "").unwrap();
                assert!(editor.wait().unwrap().success());
            } else {
                editor.kill().unwrap();
                editor.wait().unwrap();
            }
            std::fs::write(dir.join("save"), "").unwrap();
            wait(&dir.join("opener.saved"));
            wait(&dir.join("launcher.saved"));
        }
    }
}
