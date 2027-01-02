// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Git expects the base as the first stash parent, the index second and any untracked files third.
//! A stash of the work tree alone uses `pre-stash index` as its base to exclude staged changes.

use std::io;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ned_base::{BufferId, CancelToken, ItemKey, KeymapId, Pos, ViewId};
use ned_core::command::{Args, cancellable};
use ned_core::files::save;
use ned_core::list::index::{Item, ItemKind, Visit};
use ned_core::mode::ModeDef;
use ned_core::prompt::Asker;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::section::{SectionSpec, SectionWriter};
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Cx, Editor, Handler, Invocation};
use ned_git::cli::{Input, Invocation as GitInvocation};
use ned_git::diff_model::DiffModel;
use ned_git::parse::log::{self, StashEntry};
use ned_git::repo::class::Classes;
use ned_git::{RepoHandle, RepoSnapshot, Scopes, WriteOp};
use ned_platform::fs::{RemoveOpts, Vfs};
use parking_lot::Mutex;
use tokio_util::bytes::Bytes;

use crate::AsyncRun;
use crate::branch;
use crate::diff_buffer::{self, DiffArgs, Part, Query};
use crate::log::{AuthorDate, ListMargin, Margin, cells};
use crate::marks;
use crate::menus::{self, args_of, confirm, read_git, read_git_bytes, read_text, repository, run_git};
use crate::process_buffer::{self, GitRun};
use crate::revision::ReadVisit;
use crate::safety::{self, Lost, Plan};
use crate::sections::{self, Faces, GIT_MODE, GitView, SectionData, What, mode_def};
use crate::{stash_cleanup, status};

pub const STASH_MODE: &str = "git-stash";

pub const STASHES_MODE: &str = "git-stashes";

pub const STASH_SECTION_MAP: &str = "on-git-stash";

pub(crate) const MENU: &str = "git.stash";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Untracked {
    Skip,
    Include,
    IncludeIgnored,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Keep {
    Nothing,
    Index,
    /// Reverse staged changes in both the index and the work tree.
    Worktree,
    All,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Kind {
    index: bool,
    worktree: bool,
    keep: Keep,
    snapshot: bool,
}

const BOTH: Kind = Kind {
    index: true,
    worktree: true,
    keep: Keep::Nothing,
    snapshot: false,
};
const INDEX: Kind = Kind {
    index: true,
    worktree: false,
    keep: Keep::Worktree,
    snapshot: false,
};
const WORKTREE: Kind = Kind {
    index: false,
    worktree: true,
    keep: Keep::Index,
    snapshot: false,
};
const KEEP_INDEX: Kind = Kind {
    index: true,
    worktree: true,
    keep: Keep::Index,
    snapshot: false,
};
const SNAPSHOT_BOTH: Kind = Kind {
    index: true,
    worktree: true,
    keep: Keep::All,
    snapshot: true,
};
const SNAPSHOT_INDEX: Kind = Kind {
    index: true,
    worktree: false,
    keep: Keep::All,
    snapshot: true,
};
const SNAPSHOT_WORKTREE: Kind = Kind {
    index: false,
    worktree: true,
    keep: Keep::All,
    snapshot: true,
};

impl Untracked {
    pub(crate) fn of(args: &[impl AsRef<str>]) -> Self {
        args.iter().map(AsRef::as_ref).take_while(|a| *a != "--").fold(
            Self::Skip,
            |previous, arg| match arg {
                "--all" => Self::IncludeIgnored,
                "--include-untracked" => Self::Include,
                _ => previous,
            },
        )
    }

    pub(crate) fn listing(self) -> Option<&'static [&'static str]> {
        match self {
            Self::Skip => None,
            Self::Include => Some(&["ls-files", "-z", "--others", "--exclude-standard"]),
            Self::IncludeIgnored => Some(&["ls-files", "-z", "--others"]),
        }
    }

    pub(crate) async fn files(self, repo: &RepoHandle) -> Result<Bytes, CmdError> {
        match self.listing() {
            Some(args) => read_git_bytes(repo, args).await,
            None => Ok(Bytes::new()),
        }
    }
}

/// Only write objects or a temporary index here. `index` is an editor path that
/// Git needs in the repository host's path syntax.
pub(super) async fn plumb(
    repo: &RepoHandle,
    index: Option<&PathBuf>,
    args: &[&str],
    input: Option<Bytes>,
) -> Result<Bytes, CmdError> {
    let mut inv = GitInvocation::new(Classes::READ | Classes::READ_INDEX, args.iter().copied());
    if let Some(index) = index {
        let on_host = crate::suffixes::git_path(&repo.paths().worktree, index)?;
        inv = inv.env("GIT_INDEX_FILE", Some(on_host));
    }
    if let Some(input) = input {
        inv = inv.input(Input::Bytes(input));
    }
    let command = args.first().copied().unwrap_or("git");
    repo.run(inv, CancelToken::detached())
        .await
        .and_then(|out| out.complete_stdout(command))
        .map_err(sections::git_error)
}

pub(super) async fn plumb_oid(
    repo: &RepoHandle,
    index: Option<&PathBuf>,
    args: &[&str],
) -> Result<String, CmdError> {
    let out = plumb(repo, index, args, None).await?;
    Ok(String::from_utf8_lossy(&out).trim().to_owned())
}

async fn commit_tree(
    repo: &RepoHandle,
    index: Option<&PathBuf>,
    message: &str,
    tree: &str,
    parents: &[&str],
) -> Result<String, CmdError> {
    let mut args = vec![
        "-c",
        "commit.gpgsign=false",
        "commit-tree",
        "--no-gpg-sign",
        "-m",
        message,
    ];
    for p in parents {
        args.extend(["-p", p]);
    }
    args.push(tree);
    plumb_oid(repo, index, &args).await
}

pub(super) fn nul_paths(out: &[u8]) -> Vec<&[u8]> {
    out.split(|b| *b == 0).filter(|p| !p.is_empty()).collect()
}

pub(super) struct TempIndex {
    pub(super) path: PathBuf,
}

static TEMP_INDEX: AtomicU64 = AtomicU64::new(0);

impl TempIndex {
    pub(super) fn new(repo: &RepoHandle) -> TempIndex {
        let n = TEMP_INDEX.fetch_add(1, Ordering::Relaxed);
        let name = format!("index.ned.{}.{n}", std::process::id());
        TempIndex {
            path: repo.paths().git_dir.join(name),
        }
    }

    pub(super) async fn remove(self, vfs: &dyn Vfs) {
        // Git creates the index on first write, so it may never exist.
        drop(vfs.remove(&self.path, RemoveOpts::default()).await);
    }
}

struct Head {
    branch: String,
    oid: String,
    commit: String,
}

impl Head {
    async fn read(repo: &RepoHandle, branch: String) -> Result<Head, CmdError> {
        let line = read_git(repo, &["log", "-1", "--format=%H %h %s", "HEAD"]).await?;
        let (oid, commit) = line
            .trim_end()
            .split_once(' ')
            .ok_or_else(|| CmdError::user("Missing HEAD"))?;
        Ok(Head {
            branch,
            oid: oid.to_owned(),
            commit: commit.to_owned(),
        })
    }

    fn summary(&self) -> String {
        format!("{}: {}", self.branch, self.commit)
    }

    async fn index_commit(&self, repo: &RepoHandle, tree: &str, parent: &str) -> Result<String, CmdError> {
        commit_tree(
            repo,
            None,
            &format!("index on {}", self.summary()),
            tree,
            &[parent],
        )
        .await
    }
}

async fn create(
    core: &AsyncCx,
    repo: &RepoHandle,
    head_of: &Head,
    message: &str,
    kind: Kind,
    untracked: &Bytes,
) -> Result<String, CmdError> {
    let summary = head_of.summary();
    crate::wip::on_index_copy(core, repo, async |copy| {
        let index_tree = plumb_oid(repo, Some(copy), &["write-tree"]).await?;
        let mut head = head_of.oid.clone();
        if kind.worktree && !kind.index {
            head = commit_tree(repo, None, "pre-stash index", &index_tree, &[&head]).await?;
        }
        let index = head_of.index_commit(repo, &index_tree, &head).await?;
        let untracked_commit = if untracked.is_empty() {
            None
        } else {
            let temp = TempIndex::new(repo);
            let made = untracked_commit(repo, &temp.path, untracked, &summary).await;
            temp.remove(&*core.services().vfs).await;
            Some(made?)
        };
        worktree_commit(
            repo,
            copy,
            message,
            kind,
            &head,
            &index,
            untracked_commit.as_deref(),
        )
        .await
    })
    .await
}

async fn untracked_commit(
    repo: &RepoHandle,
    temp: &PathBuf,
    files: &Bytes,
    summary: &str,
) -> Result<String, CmdError> {
    let args = ["update-index", "--add", "-z", "--stdin"];
    plumb(repo, Some(temp), &args, Some(files.clone())).await?;
    let tree = plumb_oid(repo, Some(temp), &["write-tree"]).await?;
    commit_tree(
        repo,
        Some(temp),
        &format!("untracked files on {summary}"),
        &tree,
        &[],
    )
    .await
}

/// `temp` must start with the index commit's tree.
async fn worktree_commit(
    repo: &RepoHandle,
    temp: &PathBuf,
    message: &str,
    kind: Kind,
    head: &str,
    index: &str,
    untracked: Option<&str>,
) -> Result<String, CmdError> {
    if kind.worktree {
        // Compared with `HEAD`, a staged new file that was deleted again would not differ and would stay.
        let args = ["diff", "-z", "--name-only", "--no-renames"];
        let changed = plumb(repo, Some(temp), &args, None).await?;
        if !changed.is_empty() {
            let args = ["update-index", "--add", "--remove", "-z", "--stdin"];
            plumb(repo, Some(temp), &args, Some(changed)).await?;
        }
    }
    let tree = plumb_oid(repo, Some(temp), &["write-tree"]).await?;
    let mut parents = vec![head, index];
    parents.extend(untracked);
    commit_tree(repo, Some(temp), message, &tree, &parents).await
}

async fn has_changes(repo: &RepoHandle, kind: Kind, untracked: &Bytes) -> Result<bool, CmdError> {
    if kind.index
        && !read_git_bytes(repo, &["diff", "-z", "--cached", "--name-only"])
            .await?
            .is_empty()
    {
        return Ok(true);
    }
    if kind.worktree
        && !read_git_bytes(repo, &["diff", "-z", "--name-only"])
            .await?
            .is_empty()
    {
        return Ok(true);
    }
    Ok(!untracked.is_empty())
}

/// `None` leaves `save` to complete the default message with `HEAD`'s summary.
async fn read_message(core: &AsyncCx, inv: &Invocation, branch: &str) -> Result<Option<String>, CmdError> {
    let initial = format!("On {branch}: ");
    let message = read_text(core, inv, "Stash message: ", &initial, None).await?;
    Ok((message != initial).then_some(message))
}

async fn prepare_index(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
) -> Result<(Head, String, Plan), CmdError> {
    let _offer = core.keep_interruptible(&inv.cancel);
    let branch = branch::head_branch(repo).await?;
    let head = Head::read(repo, branch.clone().unwrap_or_else(|| "(no branch)".to_owned())).await?;
    let plan = Plan::new("nothing was stashed").head(&safety::Head {
        branch,
        commit: Some(head.oid.clone()),
    });
    let tree = crate::wip::index_tree(core, repo).await?;
    let plan = stash_cleanup::check_staged(core, repo, plan, &tree).await?;
    inv.cancel.check()?;
    Ok((head, tree, plan))
}

async fn save(core: AsyncCx, inv: Invocation, kind: Kind) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let untracked = Untracked::of(&args_of(&core, &inv, MENU)?);
    let has_head = repo
        .run(
            GitInvocation::read(["rev-parse", "--verify", "--quiet", "HEAD"]),
            CancelToken::detached(),
        )
        .await
        .map_err(sections::git_error)?
        .success();
    if !has_head {
        return Err(CmdError::user("You do not have the initial commit yet"));
    }
    let files = untracked.files(&repo).await?;
    if !has_changes(&repo, kind, &files).await? {
        let what = match (kind.index, kind.worktree) {
            (false, _) => "unstaged",
            (_, false) => "staged",
            _ => "local",
        };
        return Err(CmdError::user(format!("No {what} changes to save")));
    }
    let (head, typed, staged) = if kind.keep == Keep::Worktree {
        let (head, tree, plan) = prepare_index(&core, &inv, &repo).await?;
        let typed = read_message(&core, &inv, &head.branch).await?;
        (head, typed, Some((tree, plan)))
    } else {
        let branch = repo.branch().unwrap_or_else(|| "(no branch)".to_owned());
        let typed = if kind.snapshot {
            None
        } else {
            read_message(&core, &inv, &branch).await?
        };
        (Head::read(&repo, branch).await?, typed, None)
    };
    let message = match typed {
        Some(message) => message,
        None if kind.snapshot => format!("WIP on {}", head.summary()),
        None => format!("On {}: {}", head.branch, head.commit),
    };
    let (stash, plan) = if let Some((tree, plan)) = staged {
        // Both commits use the exact tree checked before the prompt.
        let index = head.index_commit(&repo, &tree, &head.oid).await?;
        let stash = commit_tree(&repo, None, &message, &tree, &[&head.oid, &index]).await?;
        (stash, Some(plan))
    } else {
        (create(&core, &repo, &head, &message, kind, &files).await?, None)
    };
    // Publish before cleanup so an interrupted cleanup leaves a recoverable stash.
    let args = [
        "update-ref",
        "--create-reflog",
        "-m",
        &message,
        "refs/stash",
        &stash,
    ];
    if let Some(plan) = plan {
        safety::run_git_if(&core, &repo, Classes::REFS, &args, plan).await?;
    } else {
        run_git(&core, &repo, Classes::REFS, &args).await?;
    }
    stash_cleanup::published(
        &core,
        &repo,
        stash,
        message,
        head.oid,
        kind.keep,
        !files.is_empty(),
    )
    .await
}

async fn stash_entries(repo: &RepoHandle) -> Result<Vec<StashEntry>, CmdError> {
    let raw = read_git_bytes(repo, &["stash", "list", "-z", log::STASH_FORMAT]).await?;
    log::parse_stashes(&raw).map_err(sections::git_error)
}

/// Storing a stash again can give the same commit a different reflog subject.
pub(crate) fn listed<'a>(
    entries: impl Iterator<Item = &'a StashEntry> + Clone,
    stash: &StashEntry,
) -> Option<&'a StashEntry> {
    let mut found = entries.filter(|s| s.oid == stash.oid && s.message == stash.message);
    found.clone().find(|s| s.selector == stash.selector).or_else(|| {
        let first = found.next()?;
        found.next().is_none().then_some(first)
    })
}

/// Check before changing the work tree. Removal rechecks the record under the reflog lock.
async fn current_entry(repo: &RepoHandle, stash: &StashEntry) -> Result<StashEntry, CmdError> {
    if ned_git::remote::is_remote(&repo.paths().worktree) {
        return Err(CmdError::user(
            "Cannot safely drop a stash in a remote repository. Use git.stash_apply to keep it.",
        ));
    }
    listed(stash_entries(repo).await?.iter(), stash)
        .cloned()
        .ok_or_else(|| {
            CmdError::user(format!(
                "Stash {} is no longer in the stash list",
                short(&stash.oid)
            ))
        })
}

/// The stash at point comes first with its displayed number, even if the reflog moved.
pub(crate) async fn numbered(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
) -> Result<Vec<StashEntry>, CmdError> {
    let mut entries = stash_entries(repo).await?;
    if let Some(shown) = crate::point::AtPoint::read(core, inv)?.stash {
        entries.insert(0, shown);
    }
    Ok(entries)
}

pub(crate) fn from_snapshot(data: &SectionData) -> Option<&StashEntry> {
    let What::Stash(selector) = &data.what else {
        return None;
    };
    data.snapshot.stashes.iter().find(|s| s.selector == **selector)
}

/// Read-only commands can inspect the autostash by object ID.
pub(crate) async fn read_stash(
    core: &AsyncCx,
    inv: &Invocation,
    prompt: &str,
) -> Result<(RepoHandle, StashEntry), CmdError> {
    let point = crate::point::AtPoint::read_stash(core, inv)?;
    if let Some(oid) = point.autostash {
        let repo = repository(core, inv).await?;
        let stash = resolve_stash(&repo, &oid).await?;
        return Ok((repo, stash));
    }
    choose_stash(core, inv, prompt, point.stash).await
}

async fn listed_stash(
    core: &AsyncCx,
    inv: &Invocation,
    prompt: &str,
) -> Result<(RepoHandle, StashEntry), CmdError> {
    core.read(|r| sections::require_current_rows(r.editor(), inv.buffer))??;
    let point = crate::point::AtPoint::read_stash(core, inv)?;
    if point.autostash.is_some() {
        return Err(CmdError::user("The rebase manages this autostash"));
    }
    choose_stash(core, inv, prompt, point.stash).await
}

async fn stash_choices(
    core: &AsyncCx,
    inv: &Invocation,
) -> Result<(RepoHandle, Vec<StashEntry>, Asker), CmdError> {
    let ((repo, entries), asker) = menus::lookup_choices(core, inv, "Reading stashes", async {
        let repo = repository(core, inv).await?;
        let entries = stash_entries(&repo).await?;
        Ok((repo, entries))
    })
    .await?;
    Ok((repo, entries, asker))
}

/// Resolve the selection against the same list the prompt showed.
async fn choose_stash(
    core: &AsyncCx,
    inv: &Invocation,
    prompt: &str,
    shown: Option<StashEntry>,
) -> Result<(RepoHandle, StashEntry), CmdError> {
    let (repo, mut entries, asker) = stash_choices(core, inv).await?;
    let default = if let Some(mut shown) = shown {
        if let Some(entry) = listed(entries.iter(), &shown) {
            entry.selector.clone()
        } else {
            shown.selector.clone_from(&shown.oid);
            let name = shown.selector.clone();
            entries.push(shown);
            name
        }
    } else {
        entries
            .first()
            .ok_or_else(|| CmdError::user("No stash found"))?
            .selector
            .clone()
    };
    let names = entries
        .iter()
        .map(|entry| entry.selector.clone())
        .collect::<Vec<_>>();
    let name = menus::choose_with_history(core, asker, prompt, &names, Some(&default), true, None).await?;
    let stash = entries
        .into_iter()
        .find(|entry| entry.selector == name)
        .ok_or_else(|| CmdError::user("No such stash"))?;
    Ok((repo, stash))
}

/// A pending or failed refresh cannot rule out a stash. A detail view can outlive its entry.
pub(crate) fn empty_at(ed: &Editor, b: BufferId, p: Pos, view: ViewId) -> bool {
    let Some(repo) = sections::repo_of(ed, b) else {
        return false;
    };
    let snapshot = repo.snapshot();
    snapshot.rows_ready(Scopes::STASHES)
        && snapshot.live_answers().contains(Scopes::STASHES)
        && snapshot.stashes.is_empty()
        && detail(ed, b).is_none()
        && sections::value_at(ed, b, p).is_none_or(|v| v.kind != sections::SectionKind::Stash)
        && marks::chosen(ed, b, view, |w| matches!(w, What::Stash(_))).is_empty()
}

fn stash_state(ed: &Editor, b: BufferId) -> Option<&Arc<Mutex<StashState>>> {
    ed.buffers.get(b)?.ext.get()
}

/// Commands act on the installed stash even while the next visit is opening.
pub(crate) fn detail(ed: &Editor, b: BufferId) -> Option<StashEntry> {
    Some(stash_state(ed, b)?.lock().shown.as_ref()?.stash.clone())
}

pub(crate) fn groups(ed: &Editor, b: BufferId) -> [Option<Arc<Group>>; 3] {
    stash_state(ed, b)
        .and_then(|state| state.lock().requested().map(|d| d.groups.clone()))
        .unwrap_or_default()
}

pub(crate) fn show_stats(ed: &Editor, b: BufferId) -> bool {
    stash_state(ed, b).is_none_or(|state| state.lock().shown.as_ref().is_none_or(|d| d.stat))
}

pub(crate) fn shown_stash(ed: &Editor, b: BufferId) -> Option<Arc<str>> {
    detail(ed, b).map(|stash| Arc::from(stash.oid))
}

pub(super) async fn has_conflicts(repo: &RepoHandle) -> Result<bool, CmdError> {
    Ok(!read_git_bytes(repo, &["ls-files", "-z", "--unmerged"])
        .await?
        .is_empty())
}

/// New conflicts mean Git already applied the stash. Pop drops it only if `--index` succeeds.
async fn use_stash(core: &AsyncCx, repo: &RepoHandle, stash: &StashEntry, pop: bool) -> CmdResult {
    if pop {
        current_entry(repo, stash).await?;
    }
    let classes = Classes::INDEX | Classes::WORKTREE | Classes::REFS;
    let conflicted = has_conflicts(repo).await?;
    let Err(err) = run_git(core, repo, classes, &["stash", "apply", "--index", &stash.oid]).await else {
        if pop {
            remove_stash(core, repo, stash).await.map_err(|err| {
                CmdError::user(format!(
                    "Applied stash {} with its index. {err}",
                    short(&stash.oid)
                ))
            })?;
        }
        return Ok(());
    };
    if matches!(err, CmdError::Quit | CmdError::Cancelled | CmdError::Stopped(_)) {
        return Err(err);
    }
    let stash = &stash.oid;
    if !conflicted && has_conflicts(repo).await? {
        core.update(|cx| {
            cx.editor()
                .message(format!("Applied {stash} with conflicts; the stash is kept"))
        })?;
        return Ok(());
    }
    // Git 2.52 and later can request --index through configuration too.
    let fallback = ["-c", "stash.index=false", "stash", "apply", stash];
    run_git(core, repo, classes, &fallback).await?;
    core.update(|cx| {
        cx.editor()
            .message(format!("Applied {stash} without its index. The stash is kept."))
    })?;
    Ok(())
}

async fn apply_command(core: AsyncCx, inv: Invocation, pop: bool) -> CmdResult {
    let (repo, stash) = listed_stash(&core, &inv, if pop { "Pop stash" } else { "Apply stash" }).await?;
    use_stash(&core, &repo, &stash, pop).await
}

async fn drop_command(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let (repo, stash) = listed_stash(&core, &inv, "Drop stash").await?;
    drop_one(&core, &repo, inv.buffer, &stash).await
}

async fn remove_stash(
    core: &AsyncCx,
    repo: &RepoHandle,
    stash: &StashEntry,
) -> Result<(String, ned_git::WriteOutcome), CmdError> {
    let entry = current_entry(repo, stash).await?;
    let op = WriteOp::drop_stash(&entry);
    let done = process_buffer::run(core, repo, GitRun::Write(op)).await?;
    Ok((entry.selector, done))
}

async fn drop_one(core: &AsyncCx, repo: &RepoHandle, buffer: BufferId, stash: &StashEntry) -> CmdResult {
    let (selector, done) = remove_stash(core, repo, stash).await?;
    let mut message = format!("Deleted refs/{selector}");
    if let Some(oid) = ned_git::parse::log::dropped_oid(&done.output.stdout) {
        message.push_str(&format!(" (was {})", short(oid)));
    }
    core.update(|cx| sections::echo_stash_drop(cx.editor(), buffer, done.write, message))?;
    Ok(())
}

pub(super) fn short(oid: &str) -> &str {
    oid.get(..7).unwrap_or(oid)
}

async fn branch_command(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let (repo, stash) = listed_stash(&core, &inv, "Branch stash").await?;
    let name = branch_name(&core, &inv).await?;
    make_branch(&core, &repo, &name, &stash).await
}

/// Pass the commit to Git because the stash number may now name another stash.
pub(crate) async fn make_branch(
    core: &AsyncCx,
    repo: &RepoHandle,
    name: &str,
    stash: &StashEntry,
) -> CmdResult {
    current_entry(repo, stash).await?;
    run_git(
        core,
        repo,
        Classes::INDEX | Classes::WORKTREE | Classes::REFS,
        &["stash", "branch", "--", name, &stash.oid],
    )
    .await?;
    remove_stash(core, repo, stash).await.map_err(|err| {
        CmdError::user(format!(
            "Created and switched to {name}, applied stash {} with its index. {err}",
            short(&stash.oid)
        ))
    })?;
    Ok(())
}

async fn branch_name(core: &AsyncCx, inv: &Invocation) -> Result<String, CmdError> {
    let name = read_text(core, inv, "Branch name: ", "", None).await?;
    let name = name.trim().to_owned();
    if name.is_empty() {
        return Err(CmdError::user("No branch name given"));
    }
    Ok(name)
}

async fn branch_here_command(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let (repo, stash) = listed_stash(&core, &inv, "Branch stash").await?;
    let name = branch_name(&core, &inv).await?;
    branch::switch(
        &core,
        &repo,
        Classes::INDEX | Classes::WORKTREE | Classes::REFS,
        &["-c", &name],
    )
    .await?;
    use_stash(&core, &repo, &stash, false).await
}

/// Only replace the confirmed file. Writing through a symlink would overwrite its target.
async fn format_patch_command(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let (repo, stash) = read_stash(&core, &inv, "Format patch from stash").await?;
    let stash = stash.oid;
    let name = read_git(&repo, &["log", "-1", "--format=0001-%f.patch", &stash]).await?;
    let patch = read_git_bytes(
        &repo,
        &["stash", "show", "-p", "--binary", "--include-untracked", &stash],
    )
    .await?;
    let name = name.trim();
    let path = repo.paths().worktree.join(name);
    let vfs = Arc::clone(&core.services().vfs);
    let cannot_write = |err| CmdError::user(format!("Cannot write {}: {err}", path.display()));
    let mut written = vfs.write_exclusive(&path, patch.clone(), None).await;
    if matches!(&written, Err(err) if err.kind() == io::ErrorKind::AlreadyExists) {
        let stat = vfs.stat(&path).await.ok();
        let lost = Lost::patch(&repo, Arc::clone(&vfs), name)
            .await
            .map_err(|err| CmdError::UserLiteral(format!("{err}: nothing was written").into()))?;
        let plan = Plan::new("nothing was written").files(lost);
        let mut request = save::request(&core, ned_platform::fs::Expect::of(stat.as_ref()))?;
        if ned_git::remote::is_remote(&path) && stat.as_ref().is_some_and(|s| !s.tells_apart()) {
            // The patch can still change between the plan check and the end of the upload.
            let read = ned_core::files::sync::fingerprint_of(&core, &path);
            let hash = cancellable(&inv.cancel, read).await?.map_err(cannot_write)?;
            request.expected_hash = Some(hash);
        }
        if !confirm(&core, &inv, &format!("{name} exists; replace it? ")).await? {
            return Err(CmdError::user("Abort"));
        }
        plan.check(&repo).await?;
        written = save::write_file(&core, &path, patch, request).await.map(drop);
    }
    written.map_err(cannot_write)?;
    core.update(|cx| cx.editor().message(format!("Wrote {}", path.display())))?;
    Ok(())
}

/// The selector, arguments and groups used by commands belong to the installed rows.
#[derive(Default)]
struct StashState {
    shown: Option<StashDiffs>,
    pending: Option<StashDiffs>,
}

impl StashState {
    fn begin(&mut self, stash: StashEntry, subject: String, stat: bool) -> &mut StashDiffs {
        self.pending.insert(StashDiffs {
            stat,
            stash,
            subject,
            visit: CancelToken::detached(),
            groups: Default::default(),
        })
    }

    fn requested(&self) -> Option<&StashDiffs> {
        self.pending.as_ref().or(self.shown.as_ref())
    }

    fn installed(&mut self) {
        if let Some(pending) = self.pending.take() {
            self.shown = Some(pending);
        }
    }

    fn cancel_open(&mut self) {
        self.pending = None;
    }
}

struct StashDiffs {
    stat: bool,
    stash: StashEntry,
    subject: String,
    visit: CancelToken,
    groups: [Option<Arc<Group>>; 3],
}

impl Drop for StashDiffs {
    fn drop(&mut self) {
        self.visit.cancel();
    }
}

/// The same file can appear in two groups. Keep each model and its sides on the displayed heading.
pub(crate) struct Group {
    pub model: Arc<DiffModel>,
    pub query: Query,
}

impl Group {
    pub(crate) fn of<'a>(ed: &'a Editor, b: BufferId, item: &Item) -> Option<&'a Self> {
        let items = &ed.buffers.get(b)?.items;
        let mut parent = items.get(item.parent?)?;
        if Part::of(parent).is_some() {
            parent = items.get(parent.parent?)?;
        }
        parent.payload.as_deref()?.downcast_ref()
    }
}

struct StashView {
    sections: status::Sections,
    stash_map: KeymapId,
    diffs: Arc<Mutex<StashState>>,
    margin: ListMargin,
}

pub(crate) fn write_heading(
    w: &mut SectionWriter,
    faces: &Faces,
    stash: &StashEntry,
    label: &str,
    subject: &str,
    margin: Option<AuthorDate<'_>>,
) {
    w.insert(label, Some(faces.hash));
    if !subject.is_empty() {
        w.insert(" ", None);
        w.insert(subject, None);
    }
    if let Some(margin) = margin {
        let used = cells(label) + usize::from(!subject.is_empty()) + cells(subject);
        margin.write(w, used, &stash.author, stash.time);
    }
    w.heading("", None);
}

impl GitView for StashView {
    fn margin(&self, ed: &Editor) -> Option<&Mutex<Margin>> {
        self.margin.settings(ed)
    }

    fn mode(&self) -> &str {
        STASH_MODE
    }

    fn scopes(&self) -> Scopes {
        Scopes::STASHES
    }

    fn awaiting_replacement(&self) -> bool {
        self.diffs.lock().pending.is_some()
    }

    fn readiness(&self, _repo: &RepoHandle, _snapshot: &RepoSnapshot) -> sections::Readiness {
        let state = self.diffs.lock();
        let Some(diffs) = state.requested() else {
            return sections::Readiness::Cancelled;
        };
        let groups = &diffs.groups;
        diff_buffer::patch_readiness(groups.iter().flatten().map(|g| g.model.progress()))
    }

    fn cancel_open(&self, _ed: &mut Editor, _b: BufferId) {
        self.diffs.lock().cancel_open();
    }

    fn rendered(&self, _cx: &mut Cx<'_>, _b: BufferId) {
        self.diffs.lock().installed();
    }

    // A stash stays pinned to its commit. Only its unfinished groups need another read.
    fn retry_queries(&self, cx: &mut Cx<'_>, b: BufferId, repo: &RepoHandle) {
        let mut state = self.diffs.lock();
        let Some(shown) = state.requested() else { return };
        if !shown.groups.iter().flatten().any(|g| g.model.progress().failed()) {
            return;
        }
        let mut next = StashDiffs {
            stat: shown.stat,
            stash: shown.stash.clone(),
            subject: shown.subject.clone(),
            visit: CancelToken::detached(),
            groups: shown.groups.clone(),
        };
        for group in next.groups.iter_mut().flatten() {
            if group.model.progress().failed() {
                *group = read_group(cx, b, repo, &next.visit, group.query.clone());
            } else {
                // Installing the retry cancels the old group's subscription.
                watch_group(cx, b, &next.visit, &group.model);
            }
        }
        state.pending = Some(next);
        drop(state);
        sections::replace_read(cx.editor(), b);
    }

    fn build(
        &self,
        _repo: &RepoHandle,
        snapshot: &Arc<RepoSnapshot>,
        w: &mut SectionWriter,
    ) -> Result<(), CmdError> {
        let state = self.diffs.lock();
        let Some(diffs) = state.requested() else {
            return Ok(());
        };
        let faces = self.sections.faces();
        // A push or drop can change the selector while the patch stays pinned to its commit.
        let label = if (snapshot.answered - snapshot.failed).contains(Scopes::STASHES) {
            listed(snapshot.stashes.iter(), &diffs.stash)
                .map_or(diffs.stash.oid.as_str(), |s| s.selector.as_str())
        } else {
            diffs.stash.selector.as_str()
        };
        let spec = SectionSpec::new("stash", &diffs.stash.oid)
            .keymap(self.stash_map)
            .item(SectionData::item(snapshot, What::Stash(Arc::from(label))));
        w.section_with(spec, |w| {
            write_heading(w, faces, &diffs.stash, label, &diffs.subject, self.margin.rows());
        });
        w.line("", None);
        w.stamp_with(diff_buffer::ModelItem::stamp);
        for ((ty, title), group) in [
            ("unstaged", "Unstaged changes"),
            ("staged", "Staged changes"),
            ("untracked", "Untracked files"),
        ]
        .into_iter()
        .zip(&diffs.groups)
        {
            let Some(group) = group else { continue };
            let model = &group.model;
            let complete = model.progress().succeeded;
            let error = model.error();
            let files = model.files();
            if files.is_empty() {
                if let Some(error) = error {
                    w.line(&error, Some(faces.error));
                }
                continue;
            }
            let item = Item::new(ItemKind::Section { depth: 0 }).with_payload(group.clone());
            w.section_with(SectionSpec::new(ty, "").item(item), |w| {
                if complete {
                    sections::counted_heading(w, faces, title, files.len());
                    if diffs.stat {
                        let counts = files.iter().map(|f| (!f.diff().is_deferred()).then(|| f.stat()));
                        w.line(&diff_buffer::summary(counts), Some(faces.file_heading));
                    }
                } else {
                    w.heading(title, Some(faces.heading));
                }
                if let Some(error) = error {
                    w.line(&error, Some(faces.error));
                }
                let sections = self.sections.clone();
                w.deferred(Arc::new(move |w| {
                    for (i, file) in files.iter().enumerate() {
                        diff_buffer::model_file(w, &sections, i, file);
                    }
                    w.line("", None);
                }));
            });
        }
        Ok(())
    }
}

fn read_group(
    cx: &mut Cx<'_>,
    b: BufferId,
    repo: &RepoHandle,
    visit: &CancelToken,
    query: Query,
) -> Arc<Group> {
    let model =
        diff_buffer::models(cx).query(repo, repo.snapshot().generation, Arc::clone(&query.args), false);
    watch_group(cx, b, visit, &model);
    Arc::new(Group { model, query })
}

fn watch_group(cx: &mut Cx<'_>, b: BufferId, visit: &CancelToken, model: &DiffModel) {
    let mut updates = model.subscribe();
    if !updates.borrow_and_update().done {
        let current = visit.clone();
        cx.spawn(
            ned_core::runtime::TaskScope::Detached,
            "stash diff",
            move |core| {
                Box::pin(async move {
                    while updates.changed().await.is_ok() && !current.is_cancelled() {
                        let done = updates.borrow_and_update().done;
                        if core
                            .update(|cx| sections::request_render(cx.editor(), b))
                            .is_err()
                            || done
                        {
                            break;
                        }
                    }
                })
            },
        );
    }
}

async fn show_stash(
    core: &AsyncCx,
    stash: impl Future<Output = Result<(RepoHandle, StashEntry), CmdError>>,
    visit: Rc<ReadVisit>,
    args: &DiffArgs,
) -> CmdResult {
    let _interrupt = core.keep_interruptible(&visit.quit);
    let (repo, stash) = cancellable(&visit.quit, stash).await??;
    let repo = &repo;
    core.read(|r| visit.check(r.editor()))??;
    // Subject, object identity and parents come from the same commit even if the reflog moves.
    let detail = crate::menus::read_git_bytes_with_cancel(
        repo,
        &["show", "-s", "--format=%H%n%P%n%s", &stash.oid],
        visit.quit.clone(),
    )
    .await?;
    let detail = String::from_utf8_lossy(&detail);
    let mut lines = detail.lines();
    let oid = lines.next().unwrap_or_default();
    let parents: Vec<_> = lines.next().unwrap_or_default().split_whitespace().collect();
    let subject = lines.next().unwrap_or_default().to_owned();
    let [base, index, ..] = parents.as_slice() else {
        return Err(CmdError::user("Invalid stash parents"));
    };
    let ranges = [
        Some(diff_buffer::range_query(&format!("{index}..{oid}"))),
        Some(diff_buffer::range_query(&format!("{base}..{index}"))),
        parents
            .get(2)
            .map(|p| diff_buffer::root_query(p, "Untracked files")),
    ];
    core.update(|cx| {
        let ed = cx.editor();
        visit.check(ed)?;
        let sections = status::Sections::new(ed, repo)?;
        let stash_map = ed
            .reg
            .keymaps
            .id(STASH_SECTION_MAP)
            .ok_or_else(|| CmdError::user("git is not set up"))?;
        let state = sections::find_view(ed, repo, STASH_MODE)
            .and_then(|b| stash_state(ed, b).cloned())
            .unwrap_or_default();
        let view = StashView {
            sections,
            stash_map,
            diffs: Arc::clone(&state),
            margin: ListMargin::default(),
        };
        let name = format!("stash: {}", status::repo_name(repo));
        let b = sections::view_buffer(cx, repo, &name, Arc::new(view))?;
        if let Some(buffer) = cx.editor().buffers.get_mut(b) {
            buffer.ext.insert(Arc::clone(&state));
        }
        {
            let mut state = state.lock();
            let diffs = state.begin(stash, subject, args.stat());
            diffs.groups = ranges
                .map(|range| range.map(|query| read_group(cx, b, repo, &diffs.visit, args.apply(query))));
        }
        sections::request_render(cx.editor(), b);
        sections::show_read_from(cx, b, visit).inspect_err(|_| state.lock().cancel_open())
    })?
}

async fn show_command(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let visit = core.update(|cx| ReadVisit::begin(cx, Visit::Other))??;
    let args = diff_buffer::diff_args(&core, &inv)?;
    let stash = Box::pin(read_stash(&core, &inv, "Show stash"));
    show_stash(&core, stash, visit, &args).await
}

async fn resolve_stash(repo: &RepoHandle, name: &str) -> Result<StashEntry, CmdError> {
    if let Some(entry) = stash_entries(repo)
        .await?
        .into_iter()
        .find(|s| s.selector == name || s.oid == name)
    {
        return Ok(entry);
    }
    if stash_index(name).is_some() {
        return Err(CmdError::user("The stash is no longer in the stash list"));
    }
    let out = read_git_bytes(
        repo,
        &["show", "-s", "-z", "--format=%x00%H%x00%aN%x00%at%x00%s", name],
    )
    .await?;
    let mut stash = log::parse_stashes(&out)
        .map_err(sections::git_error)?
        .into_iter()
        .next()
        .ok_or_else(|| CmdError::user("No such stash"))?;
    stash.selector = name.to_owned();
    Ok(stash)
}

pub(crate) async fn open_stash(core: &AsyncCx, repo: &RepoHandle, stash: &StashEntry) -> CmdResult {
    let visit = core.update(|cx| ReadVisit::begin(cx, Visit::Other))??;
    let args = diff_buffer::diff_default(core)?;
    let stash = std::future::ready(Ok((repo.clone(), stash.clone())));
    show_stash(core, stash, visit, &args).await
}

struct StashesView {
    faces: Faces,
    stash_map: KeymapId,
    margin: ListMargin,
}

impl GitView for StashesView {
    fn margin(&self, ed: &Editor) -> Option<&Mutex<Margin>> {
        self.margin.settings(ed)
    }

    fn mode(&self) -> &str {
        STASHES_MODE
    }

    fn scopes(&self) -> Scopes {
        Scopes::STASHES
    }

    fn build(
        &self,
        _repo: &RepoHandle,
        snapshot: &Arc<RepoSnapshot>,
        w: &mut SectionWriter,
    ) -> Result<(), CmdError> {
        let margin = self.margin.rows();
        w.section_with(SectionSpec::new("stashes", ""), |w| {
            if !snapshot.stashes.is_empty() || (snapshot.answered - snapshot.failed).contains(Scopes::STASHES)
            {
                sections::counted_heading(w, &self.faces, "Stashes", snapshot.stashes.len());
            } else {
                w.heading("Stashes", Some(self.faces.heading));
            }
            for stash in snapshot.stashes.iter() {
                let rev: Arc<str> = Arc::from(stash.selector.as_str());
                let spec = SectionSpec::new("stash", &stash.oid)
                    .keymap(self.stash_map)
                    .item(SectionData::item(snapshot, What::Stash(rev)));
                w.section_with(spec, |w| {
                    write_heading(w, &self.faces, stash, &stash.selector, &stash.message, margin);
                });
            }
        });
        Ok(())
    }
}

async fn list_command(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    core.update(|cx| {
        let ed = cx.editor();
        let missing = || CmdError::user("git is not set up");
        let faces = Faces::of(ed).ok_or_else(missing)?;
        let stash_map = ed.reg.keymaps.id(STASH_SECTION_MAP).ok_or_else(missing)?;
        let name = format!("stashes: {}", status::repo_name(&repo));
        let view = StashesView {
            faces,
            stash_map,
            margin: ListMargin::default(),
        };
        let b = sections::view_buffer(cx, &repo, &name, Arc::new(view))?;
        sections::rescan(&repo, Scopes::STASHES);
        sections::show_read(cx, b, Visit::Here)
    })?
}

async fn clear_stashes(core: &AsyncCx, inv: &Invocation) -> CmdResult {
    let (repo, entries, asker) = stash_choices(core, inv).await?;
    let Some(head) = entries.into_iter().next() else {
        return Ok(());
    };
    if !menus::confirm_as(core, asker, "Drop all stashes? ").await? {
        return Err(CmdError::user("Abort"));
    }
    let op = WriteOp::clear_stashes(&head.oid);
    process_buffer::run(core, &repo, GitRun::Write(op))
        .await
        .map(drop)
}

enum Dropping {
    Chosen(Stashes),
    All,
    One,
}

pub(crate) async fn drop_or_clear(core: AsyncCx, inv: Invocation, args: Args) -> CmdResult {
    core.read(|r| sections::require_current_rows(r.editor(), inv.buffer))??;
    let dropping = core.update(|cx| {
        let Ok((b, p)) = sections::point_in(cx, &inv) else {
            return Dropping::One;
        };
        let ed = cx.editor();
        let chosen = marks::chosen(ed, b, inv.view, |what| matches!(what, What::Stash(_)));
        // Let the single-stash resolver distinguish an autostash from a pinned detail.
        if matches!(chosen.as_slice(), [(_, what)] if !droppable(what)) {
            return Dropping::One;
        }
        if let Some(stashes) = Stashes::of(ed, b, chosen) {
            Dropping::Chosen(stashes)
        } else if sections::value_at(ed, b, p).is_some_and(|v| v.kind == sections::SectionKind::Stashes) {
            Dropping::All
        } else {
            Dropping::One
        }
    })?;
    match dropping {
        Dropping::Chosen(stashes) => drop_stashes(&core, &inv, stashes).await,
        Dropping::All => clear_stashes(&core, &inv).await,
        Dropping::One => drop_command(core, inv, args).await,
    }
}

/// A rebase's autostash has no `stash@{N}` selector to drop.
pub(crate) fn droppable(what: &What) -> bool {
    matches!(what, What::Stash(stash) if stash_index(stash).is_some())
}

pub(crate) struct Stashes {
    b: BufferId,
    keys: Vec<ItemKey>,
    stashes: Vec<StashEntry>,
    names: String,
}

impl Stashes {
    fn of(ed: &Editor, b: BufferId, chosen: Vec<(ItemKey, What)>) -> Option<Stashes> {
        let buffer = ed.buffers.get(b)?;
        let (key, _) = chosen.first()?;
        let snapshot = SectionData::of(ed, b, buffer.items.get(*key)?)?.snapshot;
        let shown = detail(ed, b);
        let (keys, stashes): (Vec<_>, Vec<_>) = chosen
            .into_iter()
            .filter_map(|(key, what)| {
                let What::Stash(selector) = what else {
                    return None;
                };
                let entry = shown
                    .as_ref()
                    .filter(|s| s.selector == *selector)
                    .or_else(|| snapshot.stashes.iter().find(|s| s.selector == *selector))?;
                Some((key, entry.clone()))
            })
            .unzip();
        if stashes.is_empty() {
            return None;
        }
        let names: Vec<_> = stashes
            .iter()
            .map(|s| format!("{} \"{}\"", s.selector, s.message))
            .collect();
        let names = match names.as_slice() {
            [one] => one.clone(),
            many => format!("{} stashes ({})", many.len(), many.join(", ")),
        };
        Some(Stashes {
            b,
            keys,
            stashes,
            names,
        })
    }

    pub(crate) fn marked(ed: &Editor, b: BufferId) -> Option<Stashes> {
        Stashes::of(ed, b, marks::marked_of(ed, b, droppable))
    }
}

/// Drop oldest first because each drop renumbers older stashes.
/// Confirm even a single mark, which may be far from point.
pub(crate) async fn drop_stashes(core: &AsyncCx, inv: &Invocation, chosen: Stashes) -> CmdResult {
    let repo = repository(core, inv).await?;
    if !confirm(core, inv, &format!("Drop {}? ", chosen.names)).await? {
        return Err(CmdError::user("Abort"));
    }
    core.update(|cx| {
        let ed = cx.editor();
        marks::unmark(ed, chosen.b, &chosen.keys);
        ned_core::select::ops::deactivate(ed, inv.view);
    })?;
    let mut stashes = chosen.stashes;
    stashes.sort_by_key(|stash| std::cmp::Reverse(stash_index(&stash.selector)));
    for stash in &stashes {
        drop_one(core, &repo, chosen.b, stash).await?;
    }
    Ok(())
}

fn stash_index(stash: &str) -> Option<u32> {
    stash.strip_prefix("stash@{")?.strip_suffix('}')?.parse().ok()
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let git = ned_core::mode::named(reg.editor(), GIT_MODE)
        .ok_or_else(|| RegisterError::Invalid(Arc::from("the git-page mode is not defined")))?;
    let owner = reg.unit();
    reg.keymap(STASH_SECTION_MAP);
    reg.mode(ModeDef {
        lighter: Some(Arc::from("Stash")),
        ..mode_def(STASH_MODE, git, owner, "A stash's changes.")
    })?;
    reg.mode(ModeDef {
        lighter: Some(Arc::from("Stashes")),
        ..mode_def(STASHES_MODE, git, owner, "The stashes of a repository.")
    })?;
    let commands: [(&str, &str, AsyncRun); 17] = [
        (
            "git.stash_both",
            "Stash the staged and unstaged changes, cleaning the work tree.",
            |c, i, _| Box::pin(save(c, i, BOTH)),
        ),
        (
            "git.stash_index",
            "Stash the staged changes, taking them out of the index and work tree.",
            |c, i, _| Box::pin(save(c, i, INDEX)),
        ),
        (
            "git.stash_worktree",
            "Stash the unstaged changes, keeping the index.",
            |c, i, _| Box::pin(save(c, i, WORKTREE)),
        ),
        (
            "git.stash_keep_index",
            "Stash the staged and unstaged changes, keeping the index.",
            |c, i, _| Box::pin(save(c, i, KEEP_INDEX)),
        ),
        (
            "git.snapshot_both",
            "Save the staged and unstaged changes as a stash, leaving them in place.",
            |c, i, _| Box::pin(save(c, i, SNAPSHOT_BOTH)),
        ),
        (
            "git.snapshot_index",
            "Save the staged changes as a stash, leaving them in place.",
            |c, i, _| Box::pin(save(c, i, SNAPSHOT_INDEX)),
        ),
        (
            "git.snapshot_worktree",
            "Save the unstaged changes as a stash, leaving them in place.",
            |c, i, _| Box::pin(save(c, i, SNAPSHOT_WORKTREE)),
        ),
        (
            "git.stash_finish_cleanup",
            "Finish cleaning up the files a stash saved. Check the files named when clean-up stopped before \
             running this command. It preserves later edits and removes only untracked files that still match the stash.",
            |c, i, a| Box::pin(stash_cleanup::finish(c, i, a)),
        ),
        (
            "git.stash_apply",
            "Apply a stash, with its index when that works, keeping it. The stash defaults to the stash at point.",
            |c, i, _| Box::pin(apply_command(c, i, false)),
        ),
        (
            "git.stash_pop",
            "Apply a stash and drop its checked entry only after a successful application with the index. \
             Conflicts or a retry without the index leave the stash intact. The default is the stash at \
             point. In a remote repository use `git.stash_apply` instead.",
            |c, i, _| Box::pin(apply_command(c, i, true)),
        ),
        (
            "git.stash_drop",
            "Drop a stash or the stashes selected in Git status or the stashes list (`git.stash_list`). \
             In status, marked stashes (`git.mark`) take precedence over the selection. File and hunk \
             marks are ignored.\n\nWith no marked or selected stashes, the default is the stash at point. \
             On the Stashes heading this asks whether to drop all stashes.",
            |c, i, a| Box::pin(drop_or_clear(c, i, a)),
        ),
        (
            "git.stash_list",
            "Show the stashes of the repository.",
            |c, i, a| Box::pin(list_command(c, i, a)),
        ),
        (
            "git.stash_show",
            "Show a stash's unstaged, staged and untracked changes. The stash defaults to the stash at point.",
            |c, i, a| Box::pin(show_command(c, i, a)),
        ),
        (
            "git.stash_branch",
            "Create a branch from a stash's base, apply the stash there and drop its checked entry on \
             success. This requires a local repository. The default is the stash at point.",
            |c, i, a| Box::pin(branch_command(c, i, a)),
        ),
        (
            "git.stash_branch_here",
            "Create a branch at HEAD and apply a stash there, keeping the stash. The default is the stash at point.",
            |c, i, a| Box::pin(branch_here_command(c, i, a)),
        ),
        (
            "git.stash_format_patch",
            "Write a patch at the repository's top level, including binary changes and untracked files \
             saved in the stash. Ask before replacing an existing file. The default is the stash at point.",
            |c, i, a| Box::pin(format_patch_command(c, i, a)),
        ),
        ("git.stash_clear", "Drop every stash after asking.", |c, i, _| {
            Box::pin(async move { clear_stashes(&c, &i).await })
        }),
    ];
    for (name, doc, run) in commands {
        reg.command(CommandDef::anywhere(name, doc, Handler::Async(run)))?;
    }
    sections::define_visitor(
        reg,
        "stash",
        Rc::new(|core, b, value, how| {
            Box::pin(async move {
                let rev = value.rev.ok_or_else(|| CmdError::user("Nothing to visit here"))?;
                let repo = core
                    .read(|r| sections::repo_of(r.editor(), b))?
                    .ok_or_else(|| CmdError::user("Not a git buffer"))?;
                let args = diff_buffer::diff_default(&core)?;
                let how = if how == Visit::Here { Visit::Other } else { how };
                let visit = core.update(|cx| ReadVisit::begin(cx, how))??;
                let entry = async {
                    let stash = match value.stash {
                        Some(entry) => *entry,
                        None => resolve_stash(&repo, &rev).await?,
                    };
                    Ok((repo, stash))
                };
                show_stash(&core, entry, visit, &args).await
            })
        }),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelling_a_replacement_keeps_the_installed_stash_and_its_reads() {
        let mut state = StashState::default();
        let entry = |oid: &str| StashEntry {
            oid: oid.into(),
            ..Default::default()
        };
        let first = state.begin(entry("first"), String::new(), true).visit.clone();
        state.installed();
        let next = state.begin(entry("next"), String::new(), false).visit.clone();
        assert_eq!(state.requested().unwrap().stash.oid, "next");
        assert_eq!(state.shown.as_ref().unwrap().stash.oid, "first");
        state.cancel_open();
        assert!(next.is_cancelled());
        assert!(state.pending.is_none());
        assert_eq!(state.requested().unwrap().stash.oid, "first");
        assert!(state.requested().unwrap().visit.same(&first));
        assert!(!first.is_cancelled());
        assert!(state.requested().unwrap().stat);
    }

    #[test]
    fn last_inclusion_switch_wins_before_the_files() {
        use Untracked::*;
        assert_eq!(Untracked::of(&["--all", "--include-untracked"]), Include);
        assert_eq!(Untracked::of(&["--include-untracked", "--all"]), IncludeIgnored);
        assert_eq!(Untracked::of(&["--", "--all"]), Skip);
    }

    #[test]
    fn listings_keep_gits_bytes() {
        assert_eq!(
            nul_paths(b" lead.txt\0dir/b c\0latin\xe9\0"),
            [&b" lead.txt"[..], b"dir/b c", b"latin\xe9"]
        );
        assert!(nul_paths(b"").is_empty());
    }
}
