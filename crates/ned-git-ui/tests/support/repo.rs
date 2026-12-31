// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::path::{Path, PathBuf};

use ned_app::headless::{Harness, ext};
use ned_base::BufferId;
use ned_core::value::Value;
use ned_git::{GitService, RepoHandle};
use ned_git_ui::status;

pub(crate) fn git(h: &mut Harness, call: &str, args: Vec<Value>) -> Value {
    ext::git::call(h, call, args).unwrap_or_else(|err| panic!("t.git.{call}: {err}"))
}

pub(crate) fn fixture(h: &mut Harness, name: &str) -> PathBuf {
    let dir = git(h, "fixture", vec![Value::from(name)]);
    ned_platform::path::canonical(Path::new(dir.as_str().expect("a path"))).expect("the fixture exists")
}

/// Waits until the repositories are idle and the visible Git buffers have settled.
pub(crate) fn wait(h: &mut Harness) {
    assert_eq!(
        git(h, "wait", vec![Value::Int(20_000)]),
        Value::Bool(true),
        "the status settles"
    );
}

pub(crate) fn status_of(h: &mut Harness, dir: &Path) -> (RepoHandle, BufferId) {
    git(h, "open", vec![Value::from(dir.to_string_lossy().as_ref())]);
    let service = h
        .core()
        .read(|r| r.editor().ext.get::<GitService>().cloned())
        .expect("free")
        .expect("the editor's git service");
    let repo = service
        .repos()
        .into_iter()
        .find(|r| r.paths().worktree == dir)
        .expect("the repository's actor");
    let b = h
        .run("status", |core| status::open_status(core, repo.clone(), true))
        .expect("the status command ran")
        .expect("the status opens");
    wait(h);
    (repo, b)
}
