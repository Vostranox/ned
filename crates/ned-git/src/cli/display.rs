// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Display text for Git jobs and the process log. The original arguments go only to Git.

use std::ffi::{OsStr, OsString};

use ned_text::cluster_cells;
use unicode_segmentation::UnicodeSegmentation;

/// Strip user information only from URL authorities. An `@` elsewhere belongs to the operand.
pub fn operand(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, url)) = rest.split_once("://") {
        shown.push_str(before);
        shown.push_str("://");
        let end = url
            .find(|c: char| matches!(c, '/' | '?' | '#') || c.is_whitespace())
            .unwrap_or(url.len());
        let (authority, tail) = url.split_at(end);
        shown.push_str(authority.rsplit('@').next().unwrap_or_default());
        rest = tail;
    }
    shown.push_str(rest);
    shown
}

/// User commands may supply global options beyond the prefix added by `Invocation`.
pub(crate) fn command_args(mut args: &[OsString]) -> &[OsString] {
    while let Some((option, rest)) = args.split_first() {
        let option = option.to_string_lossy();
        if !option.starts_with('-') {
            break;
        }
        args = match &*option {
            "-c" | "-C" | "--git-dir" | "--work-tree" | "--namespace" | "--config-env" | "--super-prefix"
            | "--attr-source" | "--shallow-file" => rest.get(1..).unwrap_or_default(),
            _ => rest,
        };
    }
    args
}

/// Leave room for the mode name and spinner, and for arguments after a long path or message.
const LABEL_CELLS: usize = 56;
const ARG_CELLS: usize = 24;

/// Redact before quoting. Keep each argument on one line, including empty arguments.
fn word(arg: &OsStr) -> String {
    let text = operand(&arg.to_string_lossy());
    if text.is_empty()
        || text.contains(['"', '\''])
        || text.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        format!("{text:?}")
    } else {
        text
    }
}

pub fn command_label(args: &[OsString]) -> String {
    let mut label = String::from("git");
    for arg in command_args(args) {
        label.push(' ');
        label.push_str(&clip(&word(arg), ARG_CELLS));
        if label.len() > LABEL_CELLS && cells(&label) > LABEL_CELLS {
            return clip(&label, LABEL_CELLS);
        }
    }
    label
}

pub fn result_name(args: &[OsString]) -> String {
    let mut words = command_args(args).iter().map(|a| operand(&a.to_string_lossy()));
    let Some(word) = words.next() else {
        return "git".to_owned();
    };
    if matches!(
        &*word,
        "submodule" | "stash" | "worktree" | "remote" | "bisect" | "notes" | "sparse-checkout"
    ) && let Some(verb) = words.find(|w| !w.starts_with('-'))
    {
        return format!("{word} {verb}");
    }
    word
}

pub fn words(args: &[OsString]) -> String {
    args.iter().map(|arg| word(arg)).collect::<Vec<_>>().join(" ")
}

pub fn cells(text: &str) -> usize {
    text.graphemes(true).map(|g| usize::from(cluster_cells(g))).sum()
}

/// A wide grapheme that straddles the cut can leave one cell unused.
pub fn clip(text: &str, width: usize) -> String {
    // A tab inside a table field must not change the column of the next field.
    let normalized;
    let text = if text.contains('\t') {
        normalized = text.replace('\t', " ");
        normalized.as_str()
    } else {
        text
    };
    if cells(text) <= width {
        return text.to_owned();
    }
    let room = width.saturating_sub(1);
    let mut taken = 0;
    let mut cut = String::new();
    for cluster in text.graphemes(true) {
        taken += usize::from(cluster_cells(cluster));
        if taken > room {
            break;
        }
        cut.push_str(cluster);
    }
    cut.push('…');
    cut
}
