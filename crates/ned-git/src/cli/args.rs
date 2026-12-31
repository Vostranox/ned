// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `GIT_OPTIONAL_LOCKS=0` alone still lets `git diff` refresh index stat data.
//! Reads require explicit bare repositories because a clone can contain a directory
//! laid out like one. Write hooks may need bare repositories.
//! Use C messages so ned can parse lock errors and progress.

use std::ffi::OsString;

use crate::repo::class::Classes;

pub const GLOBAL: &[&str] = &[
    "--no-pager",
    // Leave non-ASCII paths readable. Git can still quote control bytes.
    "-c",
    "core.quotePath=false",
    "-c",
    "core.preloadIndex=true",
    "-c",
    "log.showSignature=false",
    "-c",
    "color.ui=false",
    "-c",
    "color.diff=false",
    "-c",
    "diff.noPrefix=false",
];

pub const LITERAL_PATHSPECS: &str = "--literal-pathspecs";

pub const READ_CONFIG: &[&str] = &[
    "-c",
    "diff.autoRefreshIndex=false",
    "-c",
    "safe.bareRepository=explicit",
];

pub fn prefix(classes: Classes, pathspec_magic: bool) -> Vec<OsString> {
    let mut args: Vec<OsString> = GLOBAL.iter().map(OsString::from).collect();
    if !pathspec_magic {
        args.push(LITERAL_PATHSPECS.into());
    }
    if classes.is_read() {
        args.extend(READ_CONFIG.iter().map(OsString::from));
    }
    args
}

/// `--submodule=diff` starts a separate diff without these restrictions.
pub fn plain_diffs(argv: &mut Vec<OsString>) {
    let mut paths = false;
    argv.retain(|arg| {
        paths |= arg == "--";
        paths
            || !matches!(
                arg.to_str(),
                Some("--ext-diff" | "--textconv" | "--submodule=diff")
            )
    });
    let args = super::display::command_args(argv);
    let word = |n: usize| args.get(n).and_then(|arg| arg.to_str());
    let words = match (word(0), word(1)) {
        (
            Some(
                "diff" | "log" | "show" | "blame" | "format-patch" | "diff-tree" | "diff-index"
                | "diff-files",
            ),
            _,
        ) => 1,
        (Some("stash" | "reflog"), Some("show")) => 2,
        _ => return,
    };
    // Keep existing options in place. A name after `--` is always a path.
    let mut at = argv.len() - args.len() + words;
    for flag in ["--no-ext-diff", "--no-textconv"] {
        if let Some(i) = argv
            .iter()
            .take_while(|arg| *arg != "--")
            .position(|arg| arg == flag)
        {
            at = i + 1;
        } else {
            argv.insert(at, flag.into());
            at += 1;
        }
    }
}

pub fn env(classes: Classes) -> Vec<(OsString, Option<OsString>)> {
    let mut env = vec![
        (OsString::from("GIT_PAGER"), Some(OsString::from("cat"))),
        (OsString::from("LC_MESSAGES"), Some(OsString::from("C"))),
        (OsString::from("LANGUAGE"), None),
    ];
    if classes.is_read() {
        env.push((OsString::from("GIT_OPTIONAL_LOCKS"), Some(OsString::from("0"))));
    }
    // Fail an unexpected edit request before Git can launch an external editor.
    if !classes.contains(Classes::EDITOR) {
        env.push((OsString::from("GIT_EDITOR"), Some(OsString::from("false"))));
        env.push((
            OsString::from("GIT_SEQUENCE_EDITOR"),
            Some(OsString::from("false")),
        ));
    }
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_diffs_keep_other_options_and_literal_file_names() {
        let mut args = [
            "diff",
            "--cached",
            "--no-ext-diff",
            "--textconv",
            "--",
            "--textconv",
            "--no-textconv",
        ]
        .map(OsString::from)
        .to_vec();
        plain_diffs(&mut args);
        plain_diffs(&mut args);
        assert_eq!(
            args,
            [
                "diff",
                "--cached",
                "--no-ext-diff",
                "--no-textconv",
                "--",
                "--textconv",
                "--no-textconv",
            ]
        );
    }
}
