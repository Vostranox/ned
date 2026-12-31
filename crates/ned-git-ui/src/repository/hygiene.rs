// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, CancelToken, ViewId};
use ned_core::command::Args;
use ned_core::event::bus::{Scope, Subscription};
use ned_core::event::kinds::EventKind;
use ned_core::option::opt;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::value::{Callback, Handle, Value};
use ned_core::{AsyncCx, CmdError, CmdResult, Cx, Invocation};
use ned_git::cli::Invocation as GitInvocation;
use ned_git::repo::class::Classes;
use ned_git::{RepoHandle, Scopes};
use rustc_hash::FxHashSet;

use crate::menus::{confirm, git_true, read_config, repository, run_git};
use crate::sections;
use crate::status::STATUS_MODE;
use crate::suffixes::register;

ned_core::declare_options! {
    /// Whether the first status buffer of a large repository (10 000 tracked files or more) says in the echo
    /// area which of git's speed-ups it lacks (the untracked cache, the file system monitor, the commit
    /// graph), once a session; `git.repository_hygiene` turns them on.
    pub HYGIENE_OFFERS: bool = "git.hygiene_offers", default true, scopes GLOBAL, example false;
}

pub const LARGE: u32 = 10_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Missing {
    untracked_cache: bool,
    fsmonitor: bool,
    commit_graph: bool,
}

impl Missing {
    fn any(self) -> bool {
        self.untracked_cache || self.fsmonitor || self.commit_graph
    }

    fn names(self) -> Vec<&'static str> {
        [
            (self.untracked_cache, "the untracked cache"),
            (self.fsmonitor, "the file system monitor"),
            (self.commit_graph, "the commit graph"),
        ]
        .into_iter()
        .filter_map(|(missing, name)| missing.then_some(name))
        .collect()
    }
}

async fn probe(repo: &RepoHandle, args: &[&str]) -> (bool, String) {
    match repo
        .run(GitInvocation::read(args.iter().copied()), CancelToken::detached())
        .await
    {
        Ok(out) => {
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            (out.success(), text)
        }
        Err(_) => (false, String::new()),
    }
}

/// Skip support probes in the status buffer. The untracked cache test writes in the
/// work tree and the monitor probe checks the daemon.
async fn missing(core: &AsyncCx, repo: &RepoHandle, probe: bool) -> Result<Missing, CmdError> {
    let config = read_config(repo).await?;
    let set = |key: &str| config.get(key).is_some_and(git_true);
    let untracked_cache = !set("core.untrackedCache")
        && (!probe
            || self::probe(repo, &["update-index", "--test-untracked-cache"])
                .await
                .0);
    let fsmonitor = config.get("core.fsmonitor").is_none()
        && (!probe || {
            let (_, said) = self::probe(repo, &["fsmonitor--daemon", "status"]).await;
            said.contains("is watching") || said.contains("is not watching")
        });
    let vfs = Arc::clone(&core.services().vfs);
    let info = repo.paths().common_dir.join("objects/info");
    let graph = vfs.stat(&info.join("commit-graph")).await.is_ok()
        || vfs.stat(&info.join("commit-graphs")).await.is_ok();
    Ok(Missing {
        untracked_cache,
        fsmonitor,
        commit_graph: !graph,
    })
}

/// Split and sparse indexes can undercount files. At worst we skip the offer.
async fn tracked_files(core: &AsyncCx, repo: &RepoHandle) -> Option<u32> {
    let vfs = Arc::clone(&core.services().vfs);
    let (header, _) = vfs
        .read_head(&repo.paths().git_dir.join("index"), INDEX_HEADER)
        .await
        .ok()?;
    index_entries(&header)
}

const INDEX_HEADER: u64 = 12;

/// The entry count of an index file's header (`DIRC`, the version, the count, big-endian).
fn index_entries(index: &[u8]) -> Option<u32> {
    let header = index.get(..12)?;
    (&header[..4] == b"DIRC").then(|| u32::from_be_bytes([header[8], header[9], header[10], header[11]]))
}

async fn hygiene(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let lacks = missing(&core, &repo, true).await?;
    if !lacks.any() {
        core.update(|cx| cx.editor().message("Nothing to turn on"))?;
        return Ok(());
    }
    if lacks.untracked_cache
        && confirm(
            &core,
            &inv,
            "Turn on git's untracked cache (core.untrackedCache)? ",
        )
        .await?
    {
        run_git(
            &core,
            &repo,
            Classes::CONFIG,
            &["config", "--local", "core.untrackedCache", "true"],
        )
        .await?;
        run_git(
            &core,
            &repo,
            Classes::INDEX,
            &["update-index", "--untracked-cache"],
        )
        .await?;
    }
    if lacks.fsmonitor
        && confirm(
            &core,
            &inv,
            "Turn on git's file system monitor (core.fsmonitor)? ",
        )
        .await?
    {
        run_git(
            &core,
            &repo,
            Classes::CONFIG,
            &["config", "--local", "core.fsmonitor", "true"],
        )
        .await?;
    }
    if lacks.commit_graph && confirm(&core, &inv, "Write the commit graph (git commit-graph write)? ").await?
    {
        let argv = ["commit-graph", "write", "--reachable", "--changed-paths"];
        run_git(&core, &repo, Classes::REFS, &argv).await?;
    }
    core.update(|_| sections::rescan(&repo, Scopes::STATUS_BUFFER))?;
    Ok(())
}

#[derive(Default)]
struct Offered(FxHashSet<PathBuf>);

fn status_shown(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(Value::Handle(Handle::Buffer(b))) = args.first() else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    if !opt(ed, HYGIENE_OFFERS, BufferId::default(), ViewId::default()) {
        return Ok(Value::Nil);
    }
    let Some(repo) = sections::repo_of(ed, *b) else {
        return Ok(Value::Nil);
    };
    if !ed
        .ext
        .get_or_default::<Offered>()
        .0
        .insert(repo.paths().git_dir.clone())
    {
        return Ok(Value::Nil);
    }
    cx.spawn(TaskScope::Detached, "git-hygiene", move |core| {
        Box::pin(async move {
            let Some(files) = tracked_files(&core, &repo).await.filter(|n| *n >= LARGE) else {
                return;
            };
            let Ok(lacks) = missing(&core, &repo, false).await else {
                return;
            };
            if lacks.any() {
                let text = format!(
                    "This repository holds {files} files; {} would make git faster (\\[git.repository_hygiene])",
                    lacks.names().join(", ")
                );
                let _ = core.update(|cx| cx.editor().message(text));
            }
        })
    });
    Ok(Value::Nil)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    register(
        reg,
        &[(
            "git.repository_hygiene",
            "Offer what makes git faster in a large repository: the untracked cache, the file system monitor \
             and the commit graph, each where git supports it.",
            |c, i, a| Box::pin(hygiene(c, i, a)),
        )],
    )?;
    reg.on(Subscription {
        id: Default::default(),
        kind: EventKind::BufferModeChanged,
        priority: 0,
        scope: Scope::ModeNamed(Arc::from(STATUS_MODE)),
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(status_shown)),
        owner: reg.unit(),
    });
    Ok(())
}
