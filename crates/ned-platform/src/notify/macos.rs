// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `UNUserNotificationCenter` needs a bundle ID, which the standalone binary lacks.
//! Pass note text as arguments so it cannot change the AppleScript.

use std::ffi::OsString;
use std::io::{self, Read};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::Note;

pub const OSASCRIPT: &str = "/usr/bin/osascript";

pub const TIMEOUT: Duration = Duration::from_secs(5);

const POLL: Duration = Duration::from_millis(10);

const SCRIPT: [&str; 3] = [
    "on run argv",
    "display notification (item 3 of argv) with title (item 1 of argv) subtitle (item 2 of argv)",
    "end run",
];

/// Put ned's name first so `osascript` never treats a leading `-` in the summary as an option.
pub fn args(note: &Note) -> Vec<OsString> {
    let mut args = Vec::with_capacity(SCRIPT.len() * 2 + 3);
    for line in SCRIPT {
        args.push(OsString::from("-e"));
        args.push(OsString::from(line));
    }
    args.extend([crate::PRODUCT_NAME, &note.summary, &note.body].map(OsString::from));
    args
}

pub fn show(note: &Note) -> io::Result<()> {
    run(Command::new(OSASCRIPT).args(args(note)))
}

fn run(command: &mut Command) -> io::Result<()> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let deadline = Instant::now() + TIMEOUT;
    let (send, errors) = std::sync::mpsc::channel();
    if let Some(mut stderr) = child.stderr.take() {
        std::thread::spawn(move || {
            let mut said = String::new();
            let _ = stderr.read_to_string(&mut said);
            let _ = send.send(said);
        });
    }
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("osascript did not end within {} s", TIMEOUT.as_secs()),
            ));
        }
        std::thread::sleep(POLL);
    };
    if status.success() {
        return Ok(());
    }
    let said = errors
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .unwrap_or_default();
    let said = said.trim();
    Err(io::Error::other(if said.is_empty() {
        format!("osascript failed ({status})")
    } else {
        format!("osascript: {said}")
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notify::Urgency;

    #[cfg(unix)]
    #[test]
    fn large_diagnostics_do_not_stall_the_notification() {
        let err =
            run(Command::new("sh").args(["-c", "printf detail >&2; head -c 262144 /dev/zero >&2; exit 1"]))
                .expect_err("failed");
        assert_eq!(err.kind(), io::ErrorKind::Other);
    }

    #[test]
    fn the_texts_are_the_scripts_arguments_after_neds_name() {
        let note = Note::new("-e \"x\"", "a \"quoted\" body", Urgency::Normal);
        let args = args(&note);
        assert_eq!(args.len(), 9);
        assert_eq!(args[0], "-e");
        assert_eq!(args[1], "on run argv");
        assert!(
            args[..6].iter().all(|a| !a.to_string_lossy().contains("quoted")),
            "the texts stay out of the script: {args:?}"
        );
        assert_eq!(
            args[6..],
            [crate::PRODUCT_NAME, "-e \"x\"", "a \"quoted\" body"].map(OsString::from)
        );
    }
}
