// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Hold the repository's WIP turn from the first write through the snapshot so another
//! command cannot change what it records. A pre-discard snapshot would delay the command.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, CommandId, ViewId};
use ned_core::command::{CommandEnd, PostInvocationHook};
use ned_core::event::bus::{Scope, Subscription};
use ned_core::event::kinds::EventKind;
use ned_core::option::opt;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::value::{Callback, Handle, Value};
use ned_core::{AsyncCx, CmdError, Cx};
use ned_git::RepoHandle;

use crate::menus::read_git;
use crate::stash::Untracked;
use crate::{sections, wip};

ned_core::declare_options! {
    /// Whether ned commits work in progress to the wip refs: each saved file of a repository to
    /// `refs/wip/wtree/<ref>`, and after a stage, unstage, discard or apply the index and the tracked files
    /// to `refs/wip/index/<ref>` and `refs/wip/wtree/<ref>` (`<ref>` the current branch's full name). Off by
    /// default.
    pub WIP_MODE: bool = "git.wip_mode", default false, scopes GLOBAL, example true;
}

const AFTER_APPLY: &[&str] = &[
    "git.stage",
    "git.stage_intent_to_add",
    "git.unstage",
    "git.discard",
    "git.reverse",
    "git.stage_all",
    "git.stage_all_untracked",
    "git.unstage_all",
];

/// These commands finish after writing, so their hook can commit the index and work tree.
const AFTER_RUN: &[&str] = &["git.apply", "git.apply_3way"];

fn on(ed: &ned_core::Editor) -> bool {
    opt(ed, WIP_MODE, BufferId::default(), ViewId::default())
}

pub(crate) fn apply_turn(
    ed: &mut ned_core::Editor,
    repo: &RepoHandle,
) -> Option<Arc<tokio::sync::Mutex<()>>> {
    on(ed).then(|| wip::turn(ed, repo))
}

fn spawn(cx: &mut Cx<'_>, name: &str, run: impl AsyncFnOnce(&AsyncCx) -> Result<(), CmdError> + 'static) {
    cx.spawn(TaskScope::Detached, name, move |core| {
        Box::pin(async move {
            if let Err(err) = run(&core).await {
                let _ = core.update(|cx| cx.editor().messages.push(format!("git wip: {err}")));
            }
        })
    });
}

fn saved(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(Value::Handle(Handle::Buffer(b))) = args.first() else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    let file: Option<PathBuf> = ed
        .buffers
        .get(*b)
        .and_then(|buffer| buffer.file.as_ref())
        .map(|f| f.canonical.clone().unwrap_or_else(|| f.path.clone()));
    let (Some(file), true) = (file, on(ed)) else {
        return Ok(Value::Nil);
    };
    spawn(cx, "git-wip-save", async move |core| {
        let dir = file.parent().unwrap_or(Path::new("/"));
        let Ok(repo) = sections::repo(core, dir).await else {
            return Ok(());
        };
        let Ok(relative) = file.strip_prefix(&repo.paths().worktree) else {
            return Ok(());
        };
        let relative = relative.to_string_lossy().into_owned();
        let turn = core.update(|cx| wip::turn(cx.editor(), &repo))?;
        let _turn = turn.lock().await;
        // Autosave must never add untracked or ignored files to WIP history.
        if wip::followed_ref(&repo).await.is_none() || !tracked(&repo, &relative).await {
            return Ok(());
        }
        let message = format!("autosave {relative} after save");
        wip::commit(core, &repo, wip::Worktree::Paths(&[relative]), &message).await
    });
    Ok(Value::Nil)
}

/// Literal pathspecs keep wildcards in a filename from matching another tracked file.
async fn tracked(repo: &RepoHandle, file: &str) -> bool {
    read_git(repo, &["ls-files", "--error-unmatch", "--", file])
        .await
        .is_ok()
}

/// Take one snapshot after the whole plan succeeds, even if it wrote several times.
pub(crate) async fn after_apply(core: &AsyncCx, repo: &RepoHandle, command: CommandId) {
    let named = core.read(|r| {
        let ed = r.editor();
        let name = ed.reg.commands.get(command).map(|def| Arc::clone(&def.name));
        name.filter(|name| on(ed) && AFTER_APPLY.contains(&&**name))
    });
    let Ok(Some(command)) = named else {
        return;
    };
    if let Err(err) = commit_applied(core, repo, &command).await {
        let _ = core.update(|cx| cx.editor().messages.push(format!("git wip: {err}")));
    }
}

struct AfterRun;

impl PostInvocationHook for AfterRun {
    fn after(&self, cx: &mut Cx<'_>, ended: &CommandEnd<'_>) {
        let ed = cx.editor();
        let Some(def) = ed.reg.commands.get(ended.command) else {
            return;
        };
        if !AFTER_RUN.contains(&&*def.name) || !on(ed) {
            return;
        }
        let command = Arc::clone(&def.name);
        let Some(repo) = sections::repo_of(ed, ended.inv.buffer) else {
            return;
        };
        let turn = wip::turn(ed, &repo);
        spawn(cx, "git-wip-apply", async move |core| {
            let _turn = turn.lock().await;
            commit_applied(core, &repo, &command).await
        });
    }
}

async fn commit_applied(core: &AsyncCx, repo: &RepoHandle, command: &str) -> Result<(), CmdError> {
    // Before the first commit there is no wip ref to commit to.
    if wip::followed_ref(repo).await.is_none() {
        return Ok(());
    }
    let message = format!("autosave tracked files after {command}");
    wip::commit(core, repo, wip::Worktree::All(Untracked::Skip), &message).await
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.post_invocation(Rc::new(AfterRun));
    reg.on(Subscription {
        id: Default::default(),
        kind: EventKind::BufferSaved,
        priority: 0,
        scope: Scope::Global,
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(saved)),
        owner: reg.unit(),
    });
    Ok(())
}
