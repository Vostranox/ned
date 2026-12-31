// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! macOS LaunchAgent. `ProcessType` is interactive to avoid background throttling.
//! launchd reads a rewritten plist at next login. Unloading a running agent would kill
//! its server, which may itself be requesting removal.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use super::{FG_DAEMON, replace_file};

pub const LABEL: &str = "ned.server";

pub fn agent_path(home: &Path) -> PathBuf {
    home.join("Library")
        .join("LaunchAgents")
        .join(format!("{LABEL}.plist"))
}

pub const LAUNCHCTL: &str = "/bin/launchctl";

pub fn launch_agent_plist(exe: &Path) -> String {
    plist(LABEL, exe)
}

fn plist(label: &str, exe: &Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{}</string>
		<string>{FG_DAEMON}</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
	<key>ProcessType</key>
	<string>Interactive</string>
</dict>
</plist>
"#,
        xml_text(label),
        xml_text(&exe.display().to_string())
    )
}

fn xml_text(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            c => escaped.push(c),
        }
    }
    escaped
}

pub(super) fn install(gui: &Path, home: &Path) -> io::Result<()> {
    install_agent(LABEL, &agent_path(home), &launch_agent_plist(gui))
}

pub(super) fn remove(home: &Path) -> io::Result<()> {
    remove_agent(LABEL, &agent_path(home))
}

fn install_agent(label: &str, path: &Path, text: &str) -> io::Result<()> {
    replace_file(path, text)?;
    if state(label)?.is_some() {
        return Ok(());
    }
    // Load now so macOS lists the login item immediately. A second server exits on its own.
    let mut bootstrap = Command::new(LAUNCHCTL);
    bootstrap.arg("bootstrap").arg(domain()).arg(path);
    succeeded(&mut bootstrap)
}

fn remove_agent(label: &str, path: &Path) -> io::Result<()> {
    if state(label)? == Some(Loaded::Waiting) {
        let mut bootout = Command::new(LAUNCHCTL);
        bootout.arg("bootout").arg(format!("{}/{label}", domain()));
        succeeded(&mut bootout)?;
    }
    match std::fs::remove_file(path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

fn domain() -> String {
    format!("gui/{}", crate::dirs::user_id())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Loaded {
    Waiting,
    Running,
}

fn state(label: &str) -> io::Result<Option<Loaded>> {
    let out = output(
        Command::new(LAUNCHCTL)
            .arg("print")
            .arg(format!("{}/{label}", domain())),
    )?;
    print_state(&out)
}

fn print_state(out: &Output) -> io::Result<Option<Loaded>> {
    if out.status.code() == Some(113) {
        return Ok(None);
    }
    check_status(out)?;
    Ok(Some(loaded_state(&String::from_utf8_lossy(&out.stdout))))
}

fn loaded_state(print: &str) -> Loaded {
    if print.lines().any(|line| line.trim_start().starts_with("pid = ")) {
        Loaded::Running
    } else {
        Loaded::Waiting
    }
}

fn output(command: &mut Command) -> io::Result<Output> {
    command.stdin(Stdio::null()).output()
}

fn succeeded(command: &mut Command) -> io::Result<()> {
    check_status(&output(command)?)
}

fn check_status(out: &Output) -> io::Result<()> {
    if out.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&out.stderr);
    let said = said.trim();
    Err(io::Error::other(format!(
        "launchctl failed ({}){}{said}",
        out.status,
        if said.is_empty() { "" } else { ": " }
    )))
}

pub(super) fn enabled(home: &Path) -> bool {
    agent_path(home).is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_odd_program_path_stays_one_string() {
        let plist = launch_agent_plist(Path::new("/Users/me/R&D <new>/ned-editor"));
        assert!(
            plist.contains("<string>/Users/me/R&amp;D &lt;new&gt;/ned-editor</string>"),
            "{plist}"
        );
    }

    /// macOS shows a “Background Items Added” notification even for this throwaway agent.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "loads a throwaway agent into the user's launchd: run by hand on a Mac"]
    fn a_throwaway_agent_installs_and_leaves_nothing_behind() {
        let label = format!("ned.test.agent-{}", std::process::id());
        let dir = std::env::temp_dir().join(format!("ned-agent-test-{}", std::process::id()));
        let path = dir.join(format!("{label}.plist"));
        let text = plist(&label, Path::new("/usr/bin/true"));
        install_agent(&label, &path, &text).expect("installed");
        assert!(state(&label).unwrap().is_some(), "loaded");
        install_agent(&label, &path, &text).expect("installed again: nothing to do");
        for _ in 0..200 {
            if state(&label).unwrap() == Some(Loaded::Waiting) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        remove_agent(&label, &path).expect("removed");
        assert_eq!(state(&label).unwrap(), None, "unloaded");
        assert!(!path.exists(), "its file gone");
        remove_agent(&label, &path).expect("removing it again does nothing");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
