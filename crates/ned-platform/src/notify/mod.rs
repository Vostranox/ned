// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Desktop notifications. Delivery blocks, so call `show` off the core and UI threads.

use std::io;

pub mod macos;

pub const MAX_SUMMARY: usize = 80;

pub const MAX_BODY: usize = 240;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Urgency {
    Low,
    #[default]
    Normal,
    Critical,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Note {
    pub summary: String,
    pub body: String,
    /// The urgency sent on Linux and Windows. macOS ignores it.
    pub urgency: Urgency,
}

impl Note {
    /// Strip control characters because the text can come from a terminal program.
    pub fn new(summary: &str, body: &str, urgency: Urgency) -> Note {
        Note {
            summary: clean(summary, MAX_SUMMARY),
            body: clean(body, MAX_BODY),
            urgency,
        }
    }
}

/// The limit counts input characters before cleaning.
fn clean(text: &str, max: usize) -> String {
    let mut out = String::with_capacity(text.len().min(max * 4));
    for (n, c) in text.chars().enumerate() {
        if n + 1 == max && text.chars().nth(max).is_some() {
            out.push('…');
            break;
        }
        match c {
            '\n' | '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

pub fn show(note: &Note) -> io::Result<()> {
    imp::show(note)
}

/// Call before opening the first window so Windows groups it with the registered shortcut.
pub fn adopt_app_id() {
    #[cfg(windows)]
    windows::adopt_app_id();
}

#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
mod imp {
    use std::io;

    use super::{Note, Urgency};

    pub(super) fn show(note: &Note) -> io::Result<()> {
        let urgency = match note.urgency {
            Urgency::Low => notify_rust::Urgency::Low,
            Urgency::Normal => notify_rust::Urgency::Normal,
            Urgency::Critical => notify_rust::Urgency::Critical,
        };
        notify_rust::Notification::new()
            .appname(crate::PRODUCT_NAME)
            .summary(&note.summary)
            .body(&note.body)
            .urgency(urgency)
            .show()
            .map(drop)
            .map_err(|err| io::Error::other(err.to_string()))
    }
}

#[cfg(target_os = "macos")]
use macos as imp;

#[cfg(windows)]
use windows as imp;

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod imp {
    use std::io;

    use super::Note;

    pub(super) fn show(_note: &Note) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "desktop notifications are not available on this system yet",
        ))
    }
}
