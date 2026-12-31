// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use ned_base::CancelToken;
use ned_base::cpu_pool::Prio;
use ned_base::reaper::Deferred;
use ned_core::command::CmdError;
use ned_core::cx::AsyncCx;
use ned_lang::grammar::dynamic::CompilerCall;
use ned_proc::{ChildContext, KillPolicy};

use super::repository::{self, Grammar};
use crate::language_install::run_program;

pub(super) struct Scratch {
    pub path: PathBuf,
}

impl Scratch {
    #[expect(
        clippy::disallowed_methods,
        reason = "the I/O lane exclusively creates the checkout directory"
    )]
    pub fn new(parent: &Path) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        ned_platform::fs::ops::create_dir_all(parent)?;
        loop {
            let path = parent.join(format!(
                ".language-new-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = ned_platform::fs::ops::remove(&self.path, ned_platform::fs::RemoveOpts { recursive: true });
    }
}

async fn git(
    core: &AsyncCx,
    dir: &Path,
    operation: &str,
    args: &[&str],
    cancel: &CancelToken,
) -> Result<String, CmdError> {
    crate::language_install::require_window(core)?;
    let jobs = &core.services().jobs;
    let call = CompilerCall {
        program: jobs.program("git".as_ref()),
        dir: dir.to_owned(),
        args: args.iter().copied().map(Into::into).collect(),
        env: Vec::new(),
    };
    let ran = run_program(
        jobs,
        "Inspecting",
        call,
        ChildContext::Git,
        KillPolicy::immediate(),
        cancel,
    )
    .await;
    if cancel.is_cancelled() {
        return Err(CmdError::Quit);
    }
    let ran = ran.map_err(|e| CmdError::user(format!("Cannot run git: {e}")))?;
    if !ran.success {
        let error = ran
            .output
            .lines()
            .map(str::trim)
            .find(|s| !s.is_empty())
            .unwrap_or("git failed");
        // A host such as GitHub answers a missing repository by asking for a login.
        if error.contains("could not read Username") {
            return Err(CmdError::user(format!(
                "Grammar {operation} failed: no repository there, or it needs a login"
            )));
        }
        return Err(CmdError::user(format!("Grammar {operation} failed: {error}")));
    }
    Ok(ran.output.trim().to_owned())
}

pub(super) async fn inspect(
    core: &AsyncCx,
    cache: PathBuf,
    url: &str,
    subpath: Option<String>,
    cancel: &CancelToken,
) -> Result<(String, Grammar, Deferred<Scratch>), CmdError> {
    let cpu = &core.services().cpu;
    let scratch = cpu
        .run(Prio::Io, cancel.clone(), move |_| Scratch::new(&cache))
        .await
        .map_err(|_| CmdError::Quit)?
        .map(Deferred::new)
        .map_err(|e| CmdError::user(format!("Cannot create grammar checkout: {e}")))?;
    git(
        core,
        &scratch.path,
        "clone",
        &[
            "-c",
            "core.autocrlf=false",
            "clone",
            "--quiet",
            "--depth=1",
            "--no-tags",
            "--no-local",
            "--",
            url,
            ".",
        ],
        cancel,
    )
    .await?;
    let rev = git(
        core,
        &scratch.path,
        "revision lookup",
        &["rev-parse", "--verify", "HEAD^{commit}"],
        cancel,
    )
    .await?;
    let rev = rev
        .lines()
        .last()
        .filter(|sha| matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| CmdError::user("Git did not return a commit ID"))?
        .to_owned();
    let (grammar, scratch) = cpu
        .run(Prio::Io, cancel.clone(), move |cancel| {
            let grammar = repository::inspect(&scratch.path, subpath.as_deref(), cancel)?;
            Ok::<_, io::Error>((grammar, scratch))
        })
        .await
        .map_err(|_| CmdError::Quit)?
        .map_err(|e| CmdError::user(e.to_string()))?;
    Ok((rev, grammar, scratch))
}
