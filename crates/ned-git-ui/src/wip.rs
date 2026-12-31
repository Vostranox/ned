// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Keep separate WIP refs for the index and work tree. Serialize snapshots per repository
//! so concurrent updates cannot pick the same parent and lose one snapshot.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ned_base::CancelToken;
use ned_core::command::Args;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, CmdResult, Editor, Invocation};
use ned_git::RepoHandle;
use ned_git::cli::{Input, Invocation as GitInvocation};
use ned_git::repo::class::Classes;
use ned_platform::fs::{RemoveOpts, SaveRequest};
use rustc_hash::FxHashMap;
use tokio::sync::Mutex;

use crate::menus::{args_of, repository, run_git};
use crate::sections;
use crate::stash::{self, Untracked};
use crate::suffixes::register;

const NAMESPACE: &str = "refs/wip/";

const MESSAGE: &str = "wip-save tracked files";

static TEMP_INDEX: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
struct Turns(FxHashMap<PathBuf, Arc<Mutex<()>>>);

pub(crate) fn turn(ed: &mut Editor, repo: &RepoHandle) -> Arc<Mutex<()>> {
    let git_dir = repo.paths().git_dir.clone();
    Arc::clone(ed.ext.get_or_default::<Turns>().0.entry(git_dir).or_default())
}

async fn plumb(repo: &RepoHandle, index: Option<&PathBuf>, args: &[&str]) -> Result<String, CmdError> {
    plumb_input(repo, index, args, Input::None).await
}

/// Git needs `index` in the repository host's path syntax.
async fn plumb_input(
    repo: &RepoHandle,
    index: Option<&PathBuf>,
    args: &[&str],
    input: Input,
) -> Result<String, CmdError> {
    let mut inv = GitInvocation::new(Classes::READ | Classes::READ_INDEX, args.iter().copied()).input(input);
    if let Some(index) = index {
        let on_host = crate::suffixes::git_path(&repo.paths().worktree, index)?;
        inv = inv.env("GIT_INDEX_FILE", Some(on_host));
    }
    let command = args.first().copied().unwrap_or("git");
    let out = repo
        .run(inv, CancelToken::detached())
        .await
        .and_then(|out| out.checked(command))
        .map_err(sections::git_error)?;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

async fn verified(repo: &RepoHandle, rev: &str) -> Option<String> {
    plumb(
        repo,
        None,
        &["rev-parse", "--verify", "--quiet", &format!("{rev}^{{commit}}")],
    )
    .await
    .ok()
    .filter(|oid| !oid.is_empty())
}

pub(crate) async fn followed_ref(repo: &RepoHandle) -> Option<String> {
    let symbolic = plumb(repo, None, &["symbolic-ref", "--quiet", "HEAD"]).await.ok();
    let followed = symbolic
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| "HEAD".to_owned());
    verified(repo, &followed).await.map(|_| followed)
}

fn wip_ref(kind: &str, followed: &str) -> String {
    format!("{NAMESPACE}{kind}{followed}")
}

/// Restart from the branch tip when the WIP ref no longer descends from it.
async fn parent_of(repo: &RepoHandle, followed: &str, wipref: &str) -> Result<String, CmdError> {
    let tip = verified(repo, followed)
        .await
        .ok_or_else(|| CmdError::user(format!("{followed} names no commit")))?;
    if verified(repo, wipref).await.is_some() {
        let base = plumb(repo, None, &["merge-base", wipref, followed]).await.ok();
        if base.as_deref() == Some(tip.as_str()) {
            return Ok(wipref.to_owned());
        }
    }
    Ok(followed.to_owned())
}

async fn commit_to(
    core: &AsyncCx,
    repo: &RepoHandle,
    wipref: &str,
    tree: &str,
    parent: &str,
    message: &str,
) -> CmdResult {
    let commit = plumb(
        repo,
        None,
        &["commit-tree", "--no-gpg-sign", "-p", parent, "-m", message, tree],
    )
    .await?;
    let args = ["update-ref", "--create-reflog", "-m", message, wipref, &commit];
    if core.invocation().is_some() {
        run_git(core, repo, Classes::REFS, &args).await.map(drop)
    } else {
        // Autosaves use the repository's internal write monitor.
        let op = ned_git::WriteOp::raw(GitInvocation::new(Classes::REFS, args));
        repo.write(op).await.map(drop).map_err(sections::git_error)
    }
}

/// Start each new WIP history with an empty commit, even if there are no changes to save.
async fn update_wipref(
    core: &AsyncCx,
    repo: &RepoHandle,
    wipref: &str,
    tree: &str,
    mut parent: String,
    message: &str,
    kind: &str,
) -> CmdResult {
    if parent != wipref {
        let start = format!("start autosaving {kind}");
        let base_tree = format!("{parent}^{{tree}}");
        commit_to(core, repo, wipref, &base_tree, &parent, &start).await?;
        parent = wipref.to_owned();
    }
    let same = repo
        .run(
            GitInvocation::read(["diff-tree", "--quiet", &parent, tree, "--"]),
            CancelToken::detached(),
        )
        .await
        .map_err(sections::git_error)?
        .success();
    if same {
        return Ok(());
    }
    commit_to(core, repo, wipref, tree, &parent, message).await
}

fn temp_index(repo: &RepoHandle) -> PathBuf {
    let n = TEMP_INDEX.fetch_add(1, Ordering::Relaxed);
    repo.paths()
        .git_dir
        .join(format!("index.ned.wip.{}.{n}", std::process::id()))
}

pub(crate) async fn on_temp_index<T>(
    core: &AsyncCx,
    repo: &RepoHandle,
    steps: impl AsyncFnOnce(&PathBuf) -> Result<T, CmdError>,
) -> Result<T, CmdError> {
    let index = temp_index(repo);
    let made = steps(&index).await;
    let vfs = Arc::clone(&core.services().vfs);
    // Git creates the index on first write, so it may never exist.
    drop(vfs.remove(&index, RemoveOpts::default()).await);
    made
}

/// A private copy lets `write-tree` cache its tree without locking the live index.
/// Keeping the stat data also lets Git skip unchanged worktree files.
pub(crate) async fn on_index_copy<T>(
    core: &AsyncCx,
    repo: &RepoHandle,
    steps: impl AsyncFnOnce(&PathBuf) -> Result<T, CmdError>,
) -> Result<T, CmdError> {
    let vfs = Arc::clone(&core.services().vfs);
    let real = repo.paths().git_dir.join("index");
    on_temp_index(core, repo, async |index| {
        match vfs.read(&real).await {
            Ok(bytes) => {
                vfs.save(index, bytes, &SaveRequest::default())
                    .await
                    .map_err(|err| CmdError::user(format!("Cannot copy the index: {err}")))?;
            }
            // A missing index represents an empty one.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(CmdError::user(format!("Cannot read the index: {err}"))),
        }
        steps(index).await
    })
    .await
}

pub(crate) async fn index_tree(core: &AsyncCx, repo: &RepoHandle) -> Result<String, CmdError> {
    on_index_copy(core, repo, async |index| {
        plumb(repo, Some(index), &["write-tree"]).await
    })
    .await
}

pub(crate) enum Worktree<'a> {
    Paths(&'a [String]),
    All(Untracked),
}

async fn worktree_tree(
    core: &AsyncCx,
    repo: &RepoHandle,
    base: &str,
    files: Worktree<'_>,
) -> Result<String, CmdError> {
    on_temp_index(core, repo, async |index| {
        plumb(repo, Some(index), &["read-tree", "--reset", "-i", base]).await?;
        match files {
            // `update-index` takes literal names and tolerates deletions absent from the temporary index.
            Worktree::Paths(files) => {
                let mut update = vec![
                    "update-index",
                    "--add",
                    "--remove",
                    "--ignore-skip-worktree-entries",
                    "--",
                ];
                let prefix = update.len();
                for batch in ned_git::ops::path_batches(files) {
                    update.truncate(prefix);
                    update.extend(batch.iter().map(String::as_str));
                    plumb(repo, Some(index), &update).await?;
                }
            }
            Worktree::All(untracked) => {
                plumb(repo, Some(index), &["add", "-u", "."]).await?;
                // write-tree omits intent-to-add paths that the live index still tracks.
                let added = crate::menus::read_git_bytes(
                    repo,
                    &[
                        "diff",
                        "--cached",
                        "--no-renames",
                        "--name-only",
                        "-z",
                        "--diff-filter=A",
                        base,
                        "--",
                    ],
                )
                .await?;
                for paths in [added, untracked.files(repo).await?]
                    .into_iter()
                    .filter(|p| !p.is_empty())
                {
                    plumb_input(
                        repo,
                        Some(index),
                        &["update-index", "--add", "--remove", "-z", "--stdin"],
                        Input::Bytes(paths),
                    )
                    .await?;
                }
            }
        }
        plumb(repo, Some(index), &["write-tree"]).await
    })
    .await
}

/// Full snapshots save the index and use that tree to decide which paths are tracked.
/// A single-file save updates only that file in the previous worktree snapshot.
pub(crate) async fn commit(
    core: &AsyncCx,
    repo: &RepoHandle,
    files: Worktree<'_>,
    message: &str,
) -> CmdResult {
    let followed = followed_ref(repo)
        .await
        .ok_or_else(|| CmdError::user("You do not have the initial commit yet"))?;
    let wtree_ref = wip_ref("wtree/", &followed);
    let parent = parent_of(repo, &followed, &wtree_ref).await?;
    let (base, message) = match files {
        Worktree::Paths(_) => (parent.clone(), message),
        Worktree::All(untracked) => {
            let index_ref = wip_ref("index/", &followed);
            let index_parent = parent_of(repo, &followed, &index_ref).await?;
            let tree = index_tree(core, repo).await?;
            update_wipref(core, repo, &index_ref, &tree, index_parent, message, "index").await?;
            let message = match untracked {
                Untracked::Skip => message,
                _ => "wip-save worktree with untracked files",
            };
            (tree, message)
        }
    };
    let tree = worktree_tree(core, repo, &base, files).await?;
    update_wipref(core, repo, &wtree_ref, &tree, parent, message, "worktree").await
}

async fn wip_commit(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let untracked = Untracked::of(&args_of(&core, &inv, stash::MENU)?);
    let turn = core.update(|cx| turn(cx.editor(), &repo))?;
    let _turn = turn.lock().await;
    commit(&core, &repo, Worktree::All(untracked), MESSAGE).await
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    register(
        reg,
        &[(
            "git.wip_commit",
            "Commit the index and every tracked file to the work-in-progress refs (refs/wip/).",
            |c, i, a| Box::pin(wip_commit(c, i, a)),
        )],
    )
}
