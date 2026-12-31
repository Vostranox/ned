// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Enabling `ned.service` starts the server at the next graphical session.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::{FG_DAEMON, replace_file};
use crate::dirs::Dirs;

pub const UNIT: &str = "ned.service";

/// The unit as `xtask/dist/linux/ned.service` ships it, with `gui` as the program.
pub fn unit_text(gui: &Path) -> String {
    format!(
        "# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
#
# The ned server as a systemd user unit: `server.autostart` installs it with ned-editor's path.

[Unit]
Description={name} editor server
PartOf=graphical-session.target
After=graphical-session.target

[Service]
Type=simple
ExecStart={} {FG_DAEMON}
Restart=on-failure
# The default KillMode=control-group stays, so a crashed server's jobs go with it; the clipboard keeper
# starts in a transient scope of its own (systemd-run --user --scope), so a copy outlives the stop.

[Install]
WantedBy=graphical-session.target
",
        exec_path(gui),
        name = crate::PRODUCT_NAME
    )
}

/// Double `%` and `$` to prevent systemd specifier and variable expansion in `ExecStart`.
/// Quoting also protects spaces, quotes and backslashes from systemd's command line parser.
pub fn exec_path(path: &Path) -> String {
    let mut text = String::new();
    for c in path.display().to_string().chars() {
        match c {
            '%' => text.push_str("%%"),
            '$' => text.push_str("$$"),
            c => text.push(c),
        }
    }
    if !text.contains(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '\\')) {
        return text;
    }
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('"');
    for c in text.chars() {
        if matches!(c, '"' | '\\') {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    quoted.push('"');
    quoted
}

pub fn unit_dir(dirs: &Dirs) -> PathBuf {
    dirs.config_base().join("systemd/user")
}

/// Reload a rewritten unit even if it is already enabled.
pub fn systemctl_calls(enable: bool, rewritten: bool, enabled: bool) -> Vec<Vec<&'static str>> {
    let mut calls = Vec::new();
    if enable && rewritten {
        calls.push(vec!["--user", "daemon-reload"]);
    }
    match (enable, enabled) {
        (true, false) => calls.push(vec!["--user", "enable", UNIT]),
        (false, true) => calls.push(vec!["--user", "disable", UNIT]),
        _ => {}
    }
    calls
}

pub fn enabled() -> io::Result<bool> {
    let out = Command::new("systemctl")
        .args(["--user", "is-enabled", UNIT])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()?;
    unit_state(out.status.success(), &out.stdout, &out.stderr)
}

fn unit_state(success: bool, stdout: &[u8], stderr: &[u8]) -> io::Result<bool> {
    if success {
        return Ok(true);
    }
    let said = String::from_utf8_lossy(stderr);
    if matches!(
        stdout.trim_ascii(),
        b"disabled" | b"masked" | b"masked-runtime" | b"static" | b"not-found"
    ) || said.trim().ends_with("No such file or directory") && said.contains(UNIT)
    {
        return Ok(false);
    }
    Err(io::Error::other(format!(
        "systemctl is-enabled failed: {}",
        said.trim()
    )))
}

pub(super) fn install(gui: &Path, dirs: &Dirs) -> io::Result<()> {
    let rewritten = write_unit(gui, dirs)?;
    run(systemctl_calls(true, rewritten, enabled()?))
}

/// Disables the unit; its file stays.
pub(super) fn remove() -> io::Result<()> {
    run(systemctl_calls(false, false, enabled()?))
}

fn run(calls: Vec<Vec<&'static str>>) -> io::Result<()> {
    for call in calls {
        let status = Command::new("systemctl")
            .args(&call)
            .stdin(Stdio::null())
            .status()?;
        if !status.success() {
            return Err(io::Error::other(format!(
                "systemctl {} failed ({status})",
                call.join(" ")
            )));
        }
    }
    Ok(())
}

fn write_unit(gui: &Path, dirs: &Dirs) -> io::Result<bool> {
    replace_file(&unit_dir(dirs).join(UNIT), &unit_text(gui))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_start_keeps_odd_paths_whole() {
        assert_eq!(exec_path(Path::new("/usr/bin/ned-editor")), "/usr/bin/ned-editor");
        assert_eq!(
            exec_path(Path::new("/opt/50%/ned-editor")),
            "/opt/50%%/ned-editor"
        );
        assert_eq!(
            exec_path(Path::new("/home/me/My Apps/ned-editor")),
            "\"/home/me/My Apps/ned-editor\""
        );
        assert_eq!(exec_path(Path::new(r#"/a"b\c"#)), r#""/a\"b\\c""#);
        assert!(
            unit_text(Path::new("/x y/ned-editor")).contains("ExecStart=\"/x y/ned-editor\" --fg-daemon")
        );
    }
}
