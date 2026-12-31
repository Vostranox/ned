// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::path::Path;
use std::sync::Arc;

use ned_base::{BufferId, CancelToken, ErrorKind, Pos, Prio};
use ned_complete::session::pick_row_with_default;
use ned_complete::source::Candidate;
use ned_core::command::args::{ArgValue, Args};
use ned_core::command::dispatch::run_nested;
use ned_core::compare::{self, Layout, Request, base::Base};
use ned_core::option::store::opt;
use ned_core::prompt::Asker;
use ned_core::redisplay::modeline::RunningActivity;
use ned_core::{AsyncCx, CmdError, CmdResult, Cx, Editor, Invocation};
use ned_git::RepoHandle;
use ned_git::cli::Invocation as GitInvocation;
use ned_git::diff_model::{DiffSource, ModelFile, name_status};
use ned_git::parse::diff::FileDiff;
use ned_git::parse::quoted_path::RepoPath;
use ned_text::{Selection, Text};
use rustc_hash::FxHashSet;

use super::in_place::point;
use super::index_side;
use super::sides::{
    Side, beside_file, beside_path, blob_side, buffer_side, empty_side, encoding_at, encoding_of, file_side,
    named_blob_side, private_side, release_blobs, staged_sides,
};
use crate::diff_buffer::{self, ModelItem, Part, Query};
use crate::gutter_ui::{CompareSides, FixedOf, HunkCompare};
use crate::menus::RefInput;
use crate::revision::{Commit, VisitOrder};
use crate::sections::{self, Change, SectionData, What};
use crate::{gutter_ui, menus, revision};

/// The gutter copy preserves line endings on revert. In a partially staged file,
/// base unstaged hunks on the index so reverting cannot undo staged changes.
pub(super) async fn hunk_compare(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    if core.read(|r| gutter_ui::gutter_of(r.editor(), inv.buffer).is_none())? {
        return Err(CmdError::user("No changes against HEAD here"));
    }
    let order = core.update(|cx| VisitOrder::begin(cx.editor()))?;
    let notice: Arc<str> = format!("Reading the file from Git ({} to cancel)", core.interrupt_key()).into();
    let reading = RunningActivity::begin_with_notice(&core, "git.hunk_compare", Arc::clone(&notice))?;
    let compare = Box::pin(gutter_ui::hunk_compare(&core, &inv));
    let HunkCompare {
        repo,
        path,
        sides,
        near,
    } = reading.wait(&inv, compare).await??;
    drop(reading);
    // The comparison says nothing as it opens, so the notice would stay.
    core.update(|cx| cx.editor().clear_echo_if(&notice))?;
    let mut fixed = None;
    let prepare = async {
        let pair = match sides {
            CompareSides::Staged { head, index } => core.update(|cx| {
                let a = private_side(cx, order, &repo, "HEAD", &path, head)?;
                let b = private_side(cx, order, &repo, revision::INDEX, &path, index)?;
                let base = Base::Buffer(a.buffer);
                Ok::<_, CmdError>((a, b, base))
            })??,
            CompareSides::Buffer {
                copy,
                of,
                reading,
                clean,
            } => {
                let b = core.read(|r| buffer_side(r.editor(), inv.buffer))??;
                let a = copy_side(&core, order, &inv, &repo, &path, copy, of).await?;
                fixed = Some((a.buffer, of, (reading, clean)));
                let base = Base::Buffer(a.buffer);
                (a, b, base)
            }
            CompareSides::Checkout { staged: true, .. } => {
                sides_of(&core, order, &repo, &path, Show::Staged, &inv.cancel).await?
            }
            CompareSides::Checkout { of, .. } => {
                let (rev, base) = match of {
                    FixedOf::Head => ("HEAD", Base::head()),
                    FixedOf::Index => (revision::INDEX, Base::Index),
                };
                let encoding = encoding_of(&core, Some(inv.buffer))?;
                let a = blob_side(&core, order, &repo, rev, &path, encoding).await?;
                let b = core.read(|r| buffer_side(r.editor(), inv.buffer))??;
                (a, b, base)
            }
        };
        // An inline hunk keeps its keys until the comparison is ready.
        core.update(|cx| {
            order.check(cx.editor())?;
            gutter_ui::end_keys(cx);
            Ok::<_, CmdError>(())
        })??;
        Ok(pair)
    };
    open_compare(&core, order, &inv, prepare, Some(near)).await?;
    if let Some((side, of, from)) = fixed {
        core.update(|cx| gutter_ui::keep_fixed_side(cx, inv.buffer, side, of, from))?;
    }
    Ok(())
}

/// Reuse the open comparison's copy so its windows keep their places.
async fn copy_side(
    core: &AsyncCx,
    order: VisitOrder,
    inv: &Invocation,
    repo: &RepoHandle,
    path: &RepoPath,
    copy: Text,
    of: FixedOf,
) -> Result<Side, CmdError> {
    let open = core.update(|cx| {
        let ed = cx.editor();
        let side = gutter_ui::fixed_side(ed, inv.buffer, of)?;
        ed.flush(side);
        let buffer = ed.buffers.get(side)?;
        Some((side, buffer.text().clone(), buffer.version()))
    })?;
    if let Some((buffer, old, version)) = open {
        let cpu = core.services().cpu.clone();
        let change = cpu
            .run(Prio::Interactive, inv.cancel.clone(), move |cancel| {
                compare::base::moved(&old, &copy, version, cancel)
            })
            .await
            .map_err(|_| CmdError::Cancelled)?
            .map_err(|_| CmdError::Cancelled)?;
        if let Some(change) = change {
            core.update(|cx| {
                order.check(cx.editor())?;
                compare::base::refill(cx, buffer, change)
            })??;
        }
        return Ok(Side::new(buffer, false));
    }
    let rev = match of {
        FixedOf::Head => "HEAD",
        FixedOf::Index => revision::INDEX,
    };
    core.update(|cx| private_side(cx, order, repo, rev, path, copy))?
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Show {
    Unstaged,
    Staged,
    Worktree,
    /// Copies into the index side stage changes.
    Stage,
}

fn file_here(core: &AsyncCx, inv: &Invocation, repo: &RepoHandle) -> Result<Option<RepoPath>, CmdError> {
    Ok(crate::point::AtPoint::read(core, inv)?.relative_file(&repo.paths().worktree))
}

pub(super) async fn compare_show(core: AsyncCx, inv: Invocation, show: Show) -> CmdResult {
    let repo = menus::repository(&core, &inv).await?;
    let prompt = match show {
        Show::Unstaged => "Show unstaged changes for file",
        Show::Staged => "Show staged changes for file",
        Show::Worktree => "Show changes in file",
        Show::Stage => "Stage file",
    };
    let path = crate::pickers::read_tracked_file(&core, &inv, &repo, prompt).await?;
    let order = core.update(|cx| VisitOrder::begin(cx.editor()))?;
    let sides = sides_of(&core, order, &repo, &path, show, &inv.cancel);
    open_compare(&core, order, &inv, sides, None).await
}

async fn sides_of(
    core: &AsyncCx,
    order: VisitOrder,
    repo: &RepoHandle,
    path: &RepoPath,
    show: Show,
    cancel: &CancelToken,
) -> Result<(Side, Side, Base), CmdError> {
    Ok(match show {
        Show::Unstaged => {
            let (index, file) = beside_file(core, order, repo, revision::INDEX, path).await?;
            (index, file, Base::Index)
        }
        Show::Staged => {
            let old = diff_buffer::rename_from(repo, path, &["--cached"], cancel).await?;
            staged_sides(core, order, repo, old.as_ref().unwrap_or(path), path).await?
        }
        Show::Worktree => {
            let old = if crate::safety::commit_with_cancel(repo, "HEAD", cancel)
                .await?
                .is_some()
            {
                diff_buffer::rename_from(repo, path, &["HEAD"], cancel).await?
            } else {
                None
            };
            worktree_sides(core, order, repo, "HEAD", path, old.as_ref()).await?
        }
        Show::Stage => {
            let file = file_side(core, repo, path).await?;
            let index = index_side::open(core, order, repo, path, file.buffer).await?;
            (index, file, Base::Index)
        }
    })
}

async fn worktree_sides(
    core: &AsyncCx,
    order: VisitOrder,
    repo: &RepoHandle,
    rev: &str,
    path: &RepoPath,
    orig: Option<&RepoPath>,
) -> Result<(Side, Side, Base), CmdError> {
    let (a, b) = beside_path(core, order, repo, rev, orig.unwrap_or(path), path).await?;
    // A revision base follows the visiting buffer's path, which may not exist in the old tree.
    let base = if orig.is_some() {
        Base::Buffer(a.buffer)
    } else {
        Base::Revision(Arc::from(rev))
    };
    Ok((a, b, base))
}

enum Revs<'a> {
    Worktree(&'a str),
    Range(&'a str, &'a str),
    Commit(&'a str, &'a Commit),
}

async fn compare_revs(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    path: &RepoPath,
    orig: Option<&RepoPath>,
    revs: Revs<'_>,
) -> CmdResult {
    let order = core.update(|cx| VisitOrder::begin(cx.editor()))?;
    let old_path = orig.unwrap_or(path);
    let sides = async {
        let (a, b) = match revs {
            Revs::Worktree(old) => {
                return worktree_sides(core, order, repo, old, path, orig).await;
            }
            Revs::Range(old, new) => {
                let encoding = encoding_at(core, repo, path)?;
                let a = blob_side(core, order, repo, old, old_path, encoding).await?;
                let b = blob_side(core, order, repo, new, path, encoding).await?;
                (a, b)
            }
            Revs::Commit(name, commit) => {
                let encoding = encoding_at(core, repo, path)?;
                let before = format!("{name}^");
                let empty = || core.update(|cx| empty_side(cx, order, repo, path))?;
                let a = match &commit.parent {
                    Some(parent) => {
                        match named_blob_side(core, order, repo, &before, parent, old_path, encoding).await {
                            // A patch can name ID^ while its headers are still loading.
                            Err(CmdError::Failed {
                                kind: ErrorKind::Io, ..
                            }) if parent.ends_with('^')
                                && first_parent(core, inv, repo, &commit.oid, name).await?.is_none() =>
                            {
                                empty()?
                            }
                            side => side?,
                        }
                    }
                    None => empty()?,
                };
                let b = named_blob_side(core, order, repo, name, &commit.oid, path, encoding).await?;
                (a, b)
            }
        };
        let base = Base::Buffer(a.buffer);
        Ok((a, b, base))
    };
    open_compare(core, order, inv, sides, None).await
}

/// Read both IDs with the file list so a moving ref cannot change the pair during the prompt.
async fn files_of(repo: &RepoHandle, rev: &str) -> Result<(Commit, Vec<FileDiff>), CmdError> {
    let out = menus::read_git_bytes(
        repo,
        &[
            "log",
            "-1",
            "-z",
            "--no-show-signature",
            "--format=%H %P",
            "--diff-merges=first-parent",
            "--name-status",
            "--find-renames",
            "--root",
            rev,
            "--",
        ],
    )
    .await?;
    // Git separates the header from the first status with NUL and a newline.
    let mut fields = out.splitn(2, |&b| b == 0);
    let header = String::from_utf8_lossy(fields.next().unwrap_or_default());
    let mut ids = header.split_ascii_whitespace();
    let oid = ids
        .next()
        .filter(|id| revision::is_full_oid(id))
        .ok_or_else(|| CmdError::user(format!("{rev} names no commit")))?;
    let commit = Commit {
        oid: Arc::from(oid),
        parent: ids.next().map(Arc::from),
    };
    let paths = fields.next().unwrap_or_default();
    let files = name_status(paths.strip_prefix(b"\n").unwrap_or(paths));
    Ok((commit, files))
}

pub(super) async fn compare_commit(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = menus::repository(&core, &inv).await?;
    let names = crate::branch::ref_names(&repo).await?;
    let rev = menus::choose_ref(
        &core,
        &inv,
        "Show commit",
        &names.all(),
        Some("HEAD"),
        RefInput::Revision,
    )
    .await?;
    show_commit_file(&core, &inv, &repo, &rev, None).await
}

async fn show_commit_file(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    rev: &str,
    untracked: Option<&str>,
) -> CmdResult {
    let (mut commit, changes) = files_of(repo, rev).await?;
    if commit.parent.is_none() {
        commit.parent = first_parent(core, inv, repo, &commit.oid, rev).await?;
    }
    let here = file_here(core, inv, repo)?;
    if let Some(tree) = untracked {
        let paths = menus::read_git_bytes_with_cancel(
            repo,
            &["ls-tree", "-rz", "--name-only", tree],
            inv.cancel.clone(),
        )
        .await?;
        let additions: Vec<_> = crate::stash::nul_paths(&paths)
            .into_iter()
            .map(RepoPath::from_bytes)
            .collect();
        // A staged deletion and an untracked addition can have the same path.
        // Keep the row index through selection so each row names its own tree.
        let tracked: FxHashSet<_> = changes.iter().map(|f| &f.path).collect();
        let overlap = additions.iter().any(|path| tracked.contains(path));
        let mut rows = Vec::new();
        let mut default = None;
        let files = changes
            .iter()
            .map(|f| (&f.path, f.status.label()))
            .chain(additions.iter().map(|path| (path, "untracked")));
        for (path, kind) in files {
            let label = if overlap {
                format!("{kind}  {}", path.label())
            } else {
                path.label().into_owned()
            };
            let row = Candidate::new(label);
            if Some(path) == here.as_ref() && default.is_none() {
                default = Some(Arc::clone(&row.text));
            }
            rows.push(row);
        }
        let default = default
            .or_else(|| rows.first().map(|row| Arc::clone(&row.text)))
            .ok_or_else(|| CmdError::user("No file selected"))?;
        let prompt = format!("File (default {default}): ");
        let i = pick_row_with_default(core, Asker::of(inv), &prompt, rows, Some(default)).await?;
        if let Some(change) = changes.get(i) {
            return compare_revs(
                core,
                inv,
                repo,
                &change.path,
                change.orig.as_ref(),
                Revs::Commit(rev, &commit),
            )
            .await;
        }
        let path = &additions[i - changes.len()];
        let added = Commit {
            oid: Arc::from(tree),
            parent: None,
        };
        return compare_revs(core, inv, repo, path, None, Revs::Commit(tree, &added)).await;
    }
    let files: Vec<_> = changes.iter().map(|change| change.path.clone()).collect();
    let here = here
        .filter(|f| files.contains(f))
        .or_else(|| files.first().cloned());
    let file = crate::pickers::choose_file(core, inv, "File", files, here.as_ref()).await?;
    let orig = changes
        .iter()
        .find(|change| change.path == file)
        .and_then(|change| change.orig.as_ref());
    compare_revs(core, inv, repo, &file, orig, Revs::Commit(rev, &commit)).await
}

/// A shallow boundary can hide a parent. Check before offering the files as additions.
async fn first_parent(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    oid: &str,
    name: &str,
) -> Result<Option<Arc<str>>, CmdError> {
    let parent = crate::safety::checking(core, inv, crate::rebase::first_parent(repo, oid, name)).await?;
    Ok(parent.map(Arc::from))
}

pub(super) async fn compare_stash(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let (repo, stash) = crate::stash::read_stash(&core, &inv, "Show stash").await?;
    let stash = stash.oid;
    let untracked = crate::safety::commit_with_cancel(&repo, &format!("{stash}^3"), &inv.cancel).await?;
    show_commit_file(&core, &inv, &repo, &stash, untracked.as_deref()).await
}

pub(super) async fn compare_range(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = menus::repository(&core, &inv).await?;
    let names = crate::branch::ref_names(&repo).await?;
    let range = menus::choose_ref(
        &core,
        &inv,
        "Compare range or commit",
        &names.all(),
        None,
        RefInput::Revision,
    )
    .await?;
    let query = diff_buffer::range_query(&range);
    let old = query.old_rev(&core, &repo, &inv.cancel).await?;
    let path = crate::pickers::read_tracked_file(&core, &inv, &repo, "File to compare").await?;
    let revs = if query.worktree {
        Revs::Worktree(&old)
    } else {
        Revs::Range(&old, &query.revs.1)
    };
    let mut ends = vec!["--end-of-options", old.as_str()];
    if !query.worktree {
        ends.push(&query.revs.1);
    }
    let orig = diff_buffer::rename_from(&repo, &path, &ends, &inv.cancel).await?;
    if let Revs::Range(old, new) = revs {
        let before = revision::held_at(&repo, old, orig.as_ref().unwrap_or(&path), inv.cancel.clone());
        let after = revision::held_at(&repo, new, &path, inv.cancel.clone());
        let pair = core
            .interruptible(&inv, futures_util::future::try_join(before, after))
            .await??;
        if matches!(pair, (revision::Held::NoFile, revision::Held::NoFile)) {
            return Err(CmdError::UserLiteral(
                format!("{} is in neither {old} nor {new}", path.label()).into(),
            ));
        }
    }
    compare_revs(&core, &inv, &repo, &path, orig.as_ref(), revs).await
}

fn comparison_at(ed: &Editor, b: BufferId, head: Pos) -> Option<(Query, Arc<ModelFile>)> {
    let (key, _) = ned_core::section::section_at(ed, b, head)?;
    let item = ed.buffers.get(b)?.items.get(key)?;
    // Live staging rows carry What, even when a query supplies their model.
    if What::of(item).is_some() {
        return None;
    }
    let found = ModelItem::of(ed, b, item)?;
    let (Part::File { file } | Part::Stat { file } | Part::Hunk { file, .. }) = found.part;
    Some((diff_buffer::query_at(ed, b, key)?, found.model.file(file)?))
}

/// With an explicit revision, `--cached` can compare the index against a commit other than `HEAD`.
fn shows_staged(source: &DiffSource) -> bool {
    match source {
        DiffSource::Staged => true,
        DiffSource::Unstaged => false,
        DiffSource::Query { args, worktree } => {
            let options = || diff_buffer::options(args).map(|a| a.to_string_lossy());
            !worktree
                && options().any(|a| a == "--cached" || a == "--staged")
                && options().all(|a| a.starts_with('-'))
        }
    }
}

fn staged_at(ed: &Editor, b: BufferId, head: Pos) -> bool {
    let Some((key, _)) = ned_core::section::section_at(ed, b, head) else {
        return false;
    };
    let Some(item) = ed.buffers.get(b).and_then(|buffer| buffer.items.get(key)) else {
        return false;
    };
    let in_status = SectionData::of(ed, b, item).is_some_and(|data| {
        matches!(
            data.what,
            What::File {
                change: Change::Staged,
                ..
            } | What::Hunk {
                change: Change::Staged,
                ..
            }
        )
    });
    in_status || ModelItem::of(ed, b, item).is_some_and(|found| shows_staged(found.model.source()))
}

async fn merge_view(core: &AsyncCx, inv: &Invocation, file: &Path) -> CmdResult {
    let b = ned_core::files::visit::find_noselect(core, file, &CancelToken::detached()).await?;
    let command = core
        .read(|r| r.editor().reg.commands.id("conflict.merge_view"))?
        .ok_or_else(|| CmdError::user("No merge view: the merge-conflicts mode is not defined"))?;
    let args = Args(smallvec::smallvec![ArgValue::Buffer(b)]);
    run_nested(core, inv, command, inv.origin, Some(args)).await
}

/// Git compares a symlink's text. Visiting its path would make the referent writable.
async fn compare_paths(
    core: &AsyncCx,
    inv: &Invocation,
    top: &Path,
    query: &Query,
    diff: &FileDiff,
) -> CmdResult {
    let [first, second] = query.files() else {
        return Err(CmdError::Cancelled);
    };
    let paths = [first, second].map(|p| diff_buffer::compared_path(top, Path::new(p)));
    let order = core.update(|cx| VisitOrder::begin(cx.editor()))?;
    let entries = core
        .interruptible(inv, core.services().vfs.lstat_many(paths.to_vec()))
        .await?;
    core.read(|r| order.check(r.editor()))??;
    let [a, b] = entries.as_slice() else {
        return Err(CmdError::Cancelled);
    };
    let entries = [a.as_ref(), b.as_ref()];
    let modes = [diff.old_mode, diff.new_mode];
    let link = |i: usize| modes[i] == Some(0o120000) || entries[i].is_some_and(|e| e.stat.is_link());
    if !link(0) && !link(1) {
        let command = core
            .read(|r| r.editor().reg.commands.id("compare.files"))?
            .ok_or(CmdError::Cancelled)?;
        let args = Args(paths.into_iter().map(ArgValue::Path).collect());
        return run_nested(core, inv, command, inv.origin, Some(args)).await;
    }
    let side = async |i: usize| {
        let file = &paths[i];
        if !link(i) {
            let b = ned_core::files::visit::find_noselect(core, file, &inv.cancel).await?;
            return Ok(Side::new(b, false));
        }
        let target = entries[i]
            .and_then(|e| e.link_target.as_ref())
            .ok_or_else(|| CmdError::user(format!("Cannot read link {}", file.display())))?;
        let read = compare::base::decoded(target.as_os_str().as_encoded_bytes(), Default::default());
        core.update(|cx| {
            order.check(cx.editor())?;
            let label = Base::Revision("symlink".into());
            let b = compare::base::git_buffer(cx, file, &label, read)?;
            order.claim(cx.editor(), b);
            Ok::<_, CmdError>(Side::new(b, true))
        })?
    };
    let sides = async {
        let a = side(0).await?;
        let base = Base::Buffer(a.buffer);
        Ok((a, side(1).await?, base))
    };
    open_compare(core, order, inv, sides, None).await
}

pub(super) async fn compare_dwim(core: AsyncCx, inv: Invocation, args: Args) -> CmdResult {
    let repo = menus::repository(&core, &inv).await?;
    let (at_point, comparison, patch, staged) = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(inv.buffer);
        let head = point(ed, &inv).ok();
        let value = head.and_then(|head| sections::value_at(ed, inv.buffer, head));
        let comparison = head.and_then(|head| comparison_at(ed, inv.buffer, head));
        let patch = head.and_then(|p| {
            let (key, _) = ned_core::section::section_at(ed, inv.buffer, p)?;
            let new = diff_buffer::plain_side(ed, inv.buffer, key, false)?;
            Some((new, diff_buffer::plain_side(ed, inv.buffer, key, true)))
        });
        let staged = head.is_some_and(|head| staged_at(ed, inv.buffer, head));
        (value, comparison, patch, staged)
    })?;
    if let Some(((path, oid), old)) = patch {
        let (orig, parent) = old.unzip();
        let commit = Commit { oid, parent };
        let revs = match commit.parent.as_deref() {
            Some(old) if !old.ends_with('^') => Revs::Range(old, &commit.oid),
            _ => Revs::Commit(&commit.oid, &commit),
        };
        return compare_revs(&core, &inv, &repo, &path, orig.as_ref(), revs).await;
    }
    if let Some(value) = &at_point
        && value.file.is_none()
        && let Some(rev) = &value.rev
    {
        return if rev.starts_with("stash@{") {
            compare_stash(core, inv, args).await
        } else {
            show_commit_file(&core, &inv, &repo, rev, None).await
        };
    }
    if let Some((query, file)) = comparison {
        let path = &file.diff().path;
        let orig = file.diff().orig.as_ref();
        let new = &*query.revs.1;
        if query.no_index() {
            return compare_paths(&core, &inv, &repo.paths().worktree, &query, file.diff()).await;
        }
        if query.is_commit() {
            let mut commit = core
                .read(|r| Commit::shown(r.editor(), inv.buffer))?
                .unwrap_or_else(|| Commit {
                    oid: Arc::clone(&query.revs.1),
                    parent: revision::is_full_oid(&query.revs.0).then(|| Arc::clone(&query.revs.0)),
                });
            if commit.parent.is_none() {
                commit.parent = first_parent(&core, &inv, &repo, &commit.oid, new).await?;
            }
            return compare_revs(&core, &inv, &repo, path, orig, Revs::Commit(new, &commit)).await;
        }
        let old = query.old_rev(&core, &repo, &inv.cancel).await?;
        let revs = if query.worktree {
            Revs::Worktree(&old)
        } else {
            Revs::Range(&old, new)
        };
        return compare_revs(&core, &inv, &repo, path, orig, revs).await;
    }
    if let Some(file) = file_here(&core, &inv, &repo)? {
        // Check the selected path without replacing the status document under the nested command.
        let query = GitInvocation::read([
            "ls-files".into(),
            "--unmerged".into(),
            "--".into(),
            file.to_os_string(),
        ]);
        let stages = repo
            .run(query, inv.cancel.clone())
            .await
            .and_then(|out| out.complete_stdout("ls-files"))
            .map_err(sections::git_error)?;
        if !stages.is_empty() {
            return merge_view(&core, &inv, &file.under(&repo.paths().worktree)).await;
        }
    }
    compare_show(core, inv, if staged { Show::Staged } else { Show::Stage }).await
}

/// A comparison owns its new blob buffers until it closes or passes them to another comparison.
async fn open_compare(
    core: &AsyncCx,
    order: VisitOrder,
    inv: &Invocation,
    sides: impl Future<Output = Result<(Side, Side, Base), CmdError>>,
    near: Option<u32>,
) -> CmdResult {
    let sides = sides.await;
    core.update(|cx| {
        release_blobs(cx.editor());
        let started = sides.and_then(|(a, b, base)| {
            order.check(cx.editor())?;
            start_compare(cx, inv, &a, &b, base, near)
        });
        match &started {
            Ok(()) => revision::comparison_opened(cx.editor(), order),
            Err(_) => revision::comparison_failed(cx.editor(), order),
        }
        started
    })?
}

fn start_compare(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    a: &Side,
    b: &Side,
    base: Base,
    near: Option<u32>,
) -> CmdResult {
    let ed = cx.editor();
    // The file can change names while Git reads the other side.
    if base.git_name().is_some()
        && let Some((path, _)) = revision::blob_of(ed, a.buffer)
        && ed.buffers.visiting(&path) != Some(b.buffer)
    {
        return Err(CmdError::Cancelled);
    }
    ned_core::view::ops::show(ed, inv.view, b.buffer).map_err(|err| CmdError::user(err.to_string()))?;
    let layout = Layout::named(&opt(ed, compare::LAYOUT, b.buffer, inv.view)).unwrap_or(Layout::SideBySide);
    let comparison = compare::start(
        cx,
        Request {
            b: b.buffer,
            a: a.buffer,
            base,
            owns_a: a.created,
            owns_b: b.created,
            owns_view: false,
            view: inv.view,
            layout,
            auto: false,
        },
    )?;
    a.opened(cx.editor(), comparison);
    index_side::reopened(cx.editor(), a.buffer);
    if let Some(line) = near {
        let ed = cx.editor();
        ed.flush(b.buffer);
        let at = ed
            .buffers
            .get(b.buffer)
            .map(|buffer| buffer.text().line_range(line).start);
        if let (Some(at), Some(view)) = (at, ed.views.get_mut(inv.view)) {
            let primary = view.sels.primary_index();
            view.sels.set(primary, Selection::at(at));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ned_app::headless::Harness;
    use ned_core::value::Value;

    #[test]
    fn an_overtaken_comparison_closes_only_what_nobody_took() {
        use std::cell::RefCell;
        use std::rc::Rc;
        use std::time::Duration;

        use ned_app::headless::{HarnessOpts, ext};
        use ned_git::GitService;

        let mut h = Harness::new(HarnessOpts {
            services: ext::services("git"),
            ..HarnessOpts::default()
        })
        .expect("harness");
        let dir = ext::git::call(&mut h, "fixture", vec![Value::from("demo")]).expect("a repository");
        ext::git::call(&mut h, "open", vec![dir]).expect("opened");
        let repo = h
            .core()
            .read(|r| r.editor().ext.get::<GitService>()?.repos().pop())
            .expect("free")
            .expect("the repository");
        let inv = h.update(|cx| {
            let ed = cx.editor();
            let frame = ed.focused_frame().expect("a frame");
            let view = ed.focused_view(frame).expect("a window");
            Invocation {
                id: ed.cmdloop.new_invocation(),
                command: ed.reg.commands.id("git.compare_worktree").expect("the command"),
                frame,
                view,
                buffer: ed.views[view].buffer,
                prompt: None,
                prefix: ned_core::command::Prefix::None,
                keys: ned_display::KeySeq::Keys(Default::default()),
                origin: ned_core::command::InvokeOrigin::Key,
                last: None,
                shift_translated: false,
                cancel: CancelToken::never(),
                press: None,
                typed: false,
            }
        });
        let done = Rc::new(RefCell::new(None));
        let result = Rc::clone(&done);
        h.run("comparisons", move |core| async move {
            let run = async {
                let path = RepoPath::from("a.txt");
                let begin = || core.update(|cx| VisitOrder::begin(cx.editor()));
                let open = |order, version: &Side, file: &Side| {
                    let sides = (version.clone(), file.clone(), Base::head());
                    let (core, inv) = (core.clone(), inv.clone());
                    async move { open_compare(&core, order, &inv, async { Ok(sides) }, None).await }
                };
                let there = |side: &Side| core.read(|r| r.editor().buffers.get(side.buffer).is_some());

                let failed = begin()?;
                let (head, _) = beside_file(&core, failed, &repo, "HEAD", &path).await?;
                let stopped = async { Err(CmdError::Cancelled) };
                assert!(matches!(
                    open_compare(&core, failed, &inv, stopped, None).await,
                    Err(CmdError::Cancelled)
                ));
                assert!(!there(&head)?, "the first side closes if the second fails");

                let first = begin()?;
                let (head, file) = beside_file(&core, first, &repo, "HEAD", &path).await?;
                let second = begin()?;
                let (same, _) = beside_file(&core, second, &repo, "HEAD", &path).await?;
                assert_eq!(same.buffer, head.buffer, "two comparisons share the version");
                assert!(same.created, "which the second one closes now");
                assert!(matches!(
                    open(first, &head, &file).await,
                    Err(CmdError::Cancelled)
                ));
                assert!(there(&head)?, "the second comparison has the buffer");

                let (index, _) = beside_file(&core, second, &repo, revision::INDEX, &path).await?;
                core.update(|cx| ned_core::view::ops::show(cx.editor(), inv.view, index.buffer))?
                    .expect("shown");
                let third = begin()?;
                assert!(matches!(
                    open(second, &index, &file).await,
                    Err(CmdError::Cancelled)
                ));
                assert!(there(&index)?, "a window shows it");
                assert!(!there(&head)?, "nobody has this one");

                let (head, _) = beside_file(&core, third, &repo, "HEAD", &path).await?;
                open(third, &head, &file).await?;
                begin()?;
                core.update(|cx| revision::comparison_failed(cx.editor(), third))?;
                assert!(there(&head)?, "an open comparison closes its buffers itself");
                Ok::<_, CmdError>(())
            };
            *result.borrow_mut() = Some(run.await);
        });
        h.wait_for(|_| done.borrow().is_some(), Duration::from_secs(20))
            .expect("the comparisons end");
        let ended = done.borrow_mut().take();
        ended.expect("ended").expect("no error");
    }
}
