// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `ned-edit` must announce OPEN before waiting so the Git engine releases the Write lane.
//! CANCELLED distinguishes a user cancellation from other failures with exit code 1.

use std::ffi::OsString;
use std::io::{IsTerminal as _, Write as _};
use std::path::Path;
use std::process::Command;

use ned_api_proto::errors::exit;
use ned_api_proto::handoff::targets;
use ned_api_proto::methods::{
    EDITOR_CANCELLED, EDITOR_FINISHED, EDITOR_MARKER, EditorWait, EditorWaitParams, GitCommit, wire_path,
};
use ned_platform::env::shell::program_name;

use crate::probe::{self, Failure};

pub fn main(args: &[OsString], socket: Option<&Path>) -> i32 {
    let target = match targets(args) {
        Some(mut files) if files.len() == 1 => files.remove(0),
        _ => return crate::usage("ned-edit takes one file (and a +LINE[:COL] before it)"),
    };
    let (path, cwd) = match (wire_path(&target.path), probe::working_directory()) {
        (Ok(path), Ok(cwd)) => (path, cwd),
        (Err(err), _) | (_, Err(err)) => return Failure::from(err).report("ned-edit"),
    };
    let git_commit = prepared_commit(&target.path);
    if let Err(code) = probe::release_cwd("ned-edit") {
        return code;
    }
    let Ok(rt) = probe::runtime() else {
        eprintln!("ned-edit: cannot start its runtime");
        return exit::FAILED;
    };
    rt.block_on(async move {
        let client = match crate::server::connect_or_start(socket, "ned-edit").await {
            Ok(client) => client,
            Err(code) => return code,
        };
        let params = EditorWaitParams {
            git_commit,
            path_location: Some(true),
            path,
            line: target.line,
            col: target.col,
            cwd,
        };
        announce(&format!("{EDITOR_MARKER}{}", target.path.display()));
        let result = client.request::<EditorWait>(&params).await;
        announce(EDITOR_FINISHED);
        match result {
            Ok(result) if result.status == "done" => exit::OK,
            Ok(result) => {
                if result.status == "cancelled" {
                    announce(EDITOR_CANCELLED);
                }
                exit::FAILED
            }
            // Git shows this line to the user, so print the message without the JSON-RPC object.
            Err(err) => Failure::Call(err).say("ned-edit: the edit session ended"),
        }
    })
}

/// Git sets GIT_INDEX_FILE even for a private index (--all, --only or paths).
/// Resolve it in Git's directory before OPEN lets another writer stage files.
/// Failure to capture a preview must never prevent editing the message.
fn prepared_commit(path: &Path) -> Option<GitCommit> {
    if path.file_name()? != "COMMIT_EDITMSG" || std::env::var_os("GIT_INDEX_FILE")?.is_empty() {
        return None;
    }
    let tree = Command::new("git").arg("write-tree").output().ok()?;
    if !tree.status.success() {
        return None;
    }
    let head = Command::new("git")
        .args(["rev-parse", "--verify", "--quiet", "HEAD"])
        .output()
        .ok()?;
    let head = match head.status.code()? {
        0 => Some(String::from_utf8(head.stdout).ok()?.trim().to_owned()),
        1 => None,
        _ => return None,
    };
    let amend = match std::env::var("NED_GIT_COMMIT").as_deref() {
        Ok("amend") => Some(true),
        Ok("new") => Some(false),
        _ => parent_amends(),
    };
    Some(GitCommit {
        tree: String::from_utf8(tree.stdout).ok()?.trim().to_owned(),
        head,
        amend,
    })
}

/// Git doesn't tell editors whether it is amending. A terminal can run
/// ned-edit directly or through the shell that quotes the editor command.
fn parent_amends() -> Option<bool> {
    let processes = ned_platform::proc::inspector();
    let mut pid = processes.parent(std::process::id())?;
    let mut args = processes.argv(pid)?;
    if matches!(program_name(args.first()?.to_str()?), "sh" | "bash" | "dash") {
        pid = processes.parent(pid)?;
        args = processes.argv(pid)?;
    }
    commit_amends(&args)
}

fn commit_amends(args: &[OsString]) -> Option<bool> {
    let (program, args) = args.split_first()?;
    let name = program_name(program.to_str()?);
    let args = if name.eq_ignore_ascii_case("git-commit") {
        args
    } else if name.eq_ignore_ascii_case("git") {
        &args[args.iter().position(|arg| arg == "commit")? + 1..]
    } else {
        return None;
    };
    let mut amend = false;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--") => break,
            Some("--amend") => amend = true,
            Some("--no-amend") => amend = false,
            // An explicit message or a path can itself be named --amend.
            Some("-m" | "--message" | "-F" | "--file" | "-t" | "--template" | "--pathspec-from-file") => {
                args.next()?;
            }
            _ => {}
        }
    }
    Some(amend)
}

/// Hooks may leave partial lines, but the Git engine recognizes markers only at line starts.
fn announce(line: &str) {
    let mut stderr = std::io::stderr().lock();
    if stderr.is_terminal() {
        return;
    }
    // A closed stderr loses the marker, but the edit session must continue.
    let _ = write!(stderr, "\n{line}\n");
    let _ = stderr.flush();
}

#[test]
fn amendments_are_distinct_from_fixups_and_paths() {
    let amends = |args: &[&str]| commit_amends(&crate::tests::args(args));
    assert_eq!(
        amends(&["git", "-C", "repo", "commit", "-a", "--amend"]),
        Some(true)
    );
    assert_eq!(amends(&["git-commit.exe", "--fixup=amend:HEAD"]), Some(false));
    assert_eq!(amends(&["git", "commit", "--", "--amend"]), Some(false));
    assert_eq!(amends(&["git", "commit", "-e", "-m", "--amend"]), Some(false));
    assert_eq!(amends(&["git", "rebase", "--continue"]), None);
}
