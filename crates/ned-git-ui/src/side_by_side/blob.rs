// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::ffi::OsString;
use std::path::Path;

use ned_base::{BufferId, CancelToken};
use ned_core::command::args::Args;
use ned_core::keymap::resolve::KeyCtx;
use ned_core::mode::activate;
use ned_core::view::ops;
use ned_core::{AsyncCx, CmdError, CmdResult, Editor, Invocation};
use ned_git::RepoHandle;
use ned_git::blobs::BlobCache;
use ned_git::parse::quoted_path::RepoPath;

use super::in_place::{in_place, point, set_point};
use super::sides::show_side;
use crate::revision::{CheckoutPath, FileVersion, Purpose, VisitOrder};
use crate::sections;
use crate::{menus, revision};

pub(crate) async fn blob_of(
    core: &AsyncCx,
    b: BufferId,
) -> Result<Option<(RepoHandle, RepoPath, String)>, CmdError> {
    let blob = core.read(|r| {
        let ed = r.editor();
        let (file, rev) = revision::blob_source(ed, b)?;
        let worktree = revision::blob_worktree(ed, b)?.to_path_buf();
        Some((file, rev, worktree, sections::repo_of(ed, b)))
    })?;
    let Some((file, rev, worktree, open)) = blob else {
        return Ok(None);
    };
    let repo = match open {
        Some(repo) => repo,
        None => sections::repo(core, &worktree).await?,
    };
    let path = relative_path(&repo, &file)?;
    Ok(Some((repo, path, rev.to_string())))
}

fn relative_path(repo: &RepoHandle, file: &Path) -> Result<RepoPath, CmdError> {
    crate::point::relative_path(file, &repo.paths().worktree)
        .ok_or_else(|| CmdError::user("The file is not in the repository"))
}

fn is_blob(ed: &Editor, b: BufferId) -> bool {
    ned_core::mode::named(ed, revision::BLOB_MODE)
        .is_some_and(|m| activate::active_minors(ed, b).contains(&m))
}

async fn file_of(core: &AsyncCx, b: BufferId) -> Result<(RepoHandle, RepoPath, Option<String>), CmdError> {
    if let Some((repo, path, rev)) = blob_of(core, b).await? {
        return Ok((repo, path, Some(rev)));
    }
    let file = core
        .read(|r| {
            r.editor()
                .buffers
                .get(b)
                .and_then(|buf| buf.file.as_ref())
                .map(|f| f.path.clone())
        })?
        .ok_or_else(|| CmdError::user("Buffer isn't visiting a file or blob"))?;
    let dir = file.parent().map(Path::to_path_buf).unwrap_or_default();
    let repo = sections::repo(core, &dir).await?;
    let path = relative_path(&repo, &file)?;
    Ok((repo, path, None))
}

#[derive(Debug, PartialEq, Eq)]
struct Step {
    oid: String,
    short: String,
    /// Use the name at this commit because `--follow` can cross a rename.
    file: RepoPath,
}

async fn file_history(
    repo: &RepoHandle,
    range: &[&str],
    file: &RepoPath,
    cancel: &CancelToken,
) -> Result<Vec<Step>, CmdError> {
    let mut args: Vec<OsString> = ["log", "-z", "--format=%H %h", "--name-only", "--follow"]
        .iter()
        .chain(range)
        .map(OsString::from)
        .collect();
    args.extend(["--".into(), file.to_os_string()]);
    let out = menus::read_git_bytes_with_cancel(repo, &args, cancel.clone()).await?;
    Ok(parse_history(&out))
}

/// The steps of `git log -z --format='%H %h' --name-only` output: `ID SHORT<NUL><LF>NAME<NUL>` each.
fn parse_history(out: &[u8]) -> Vec<Step> {
    let mut commit = None;
    out.split(|&b| b == 0)
        .filter_map(|field| match field.strip_prefix(b"\n") {
            Some(name) => {
                let (oid, short): (String, String) = commit.take()?;
                Some(Step {
                    oid,
                    short,
                    file: RepoPath::from_bytes(name),
                })
            }
            None => {
                let ids = String::from_utf8_lossy(field);
                commit = ids.split_once(' ').map(|(oid, short)| (oid.into(), short.into()));
                None
            }
        })
        .collect()
}

impl CheckoutPath {
    fn current(repo: &RepoHandle, path: &RepoPath) -> Self {
        Self {
            path: path.clone(),
            head: repo.snapshot().head.oid.clone(),
        }
    }
}

async fn visit_blob(
    core: &AsyncCx,
    order: VisitOrder,
    inv: &Invocation,
    repo: &RepoHandle,
    step: &Step,
    tip: CheckoutPath,
    line: u32,
) -> CmdResult {
    let version = FileVersion {
        repo,
        path: &step.file,
        name: &step.short,
        key: &step.oid,
        rev: &step.oid,
        purpose: Purpose::Visit,
        reader: None,
    };
    let blobs = BlobCache::shared(repo).interactive();
    let (buffer, _) = show_side(core, order, version, &blobs, &inv.cancel).await?;
    core.update(|cx| {
        let ed = cx.editor();
        order.check(ed)?;
        let dest = ed.buffers.get_mut(buffer).ok_or(CmdError::Cancelled)?;
        if tip.path != step.file {
            dest.ext.insert(tip);
        }
        Ok::<_, CmdError>(())
    })??;
    show_at(core, order, inv, buffer, line)
}

/// Take the line from the invoking window before waiting for Git.
fn begin_visit(ed: &mut Editor, inv: &Invocation) -> (VisitOrder, u32, Option<CheckoutPath>) {
    ed.flush(inv.buffer);
    let head = point(ed, inv).unwrap_or(0);
    let buffer = ed.buffers.get(inv.buffer);
    let line = buffer.map_or(0, |b| b.text().line_of(head));
    let tip = buffer.and_then(|b| b.ext.get::<CheckoutPath>()).cloned();
    (VisitOrder::begin(ed), line, tip)
}

/// The revision naming a blob may be newer than the last change to the file.
async fn last_change(
    repo: &RepoHandle,
    rev: &str,
    path: &RepoPath,
    cancel: &CancelToken,
) -> Result<Option<String>, CmdError> {
    let mut args: Vec<OsString> = ["log", "-1", "--format=%H", rev, "--"].map(OsString::from).into();
    args.push(path.to_os_string());
    let out = menus::read_git_bytes_with_cancel(repo, &args, cancel.clone()).await?;
    let oid = out.trim_ascii();
    Ok((!oid.is_empty()).then(|| String::from_utf8_lossy(oid).into_owned()))
}

/// A checkout can change while a blob stays open. Only trust a rename if walking
/// from today's HEAD reaches this exact path at the original change.
async fn next_change(
    repo: &RepoHandle,
    own: &str,
    path: &RepoPath,
    tip: &RepoPath,
    cancel: &CancelToken,
) -> Result<Option<Step>, CmdError> {
    let parents = format!("{own}^@");
    let history = file_history(repo, &["HEAD", "--not", &parents], tip, cancel).await?;
    let mut steps = history.into_iter().rev();
    Ok(steps
        .find(|s| s.oid == own && &s.file == path)
        .and_then(|_| steps.next()))
}

/// From the index or work tree, the latest committed change is already a step back.
pub(super) async fn blob_previous(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let _visit = core.keep_interruptible(&inv.cancel);
    let (order, line, tip) = core.update(|cx| begin_visit(cx.editor(), &inv))?;
    let (repo, path, rev) = file_of(&core, inv.buffer).await?;
    let tip = tip.unwrap_or_else(|| CheckoutPath::current(&repo, &path));
    let (range, at) = match rev.as_deref() {
        None | Some(revision::INDEX) => (["-1", "HEAD"], 0),
        Some(rev) => (["-2", rev], 1),
    };
    let history = file_history(&repo, &range, &path, &inv.cancel).await?;
    let step = history
        .get(at)
        .ok_or_else(|| CmdError::user("You have reached the beginning of time"))?;
    visit_blob(&core, order, &inv, &repo, step, tip, line).await
}

pub(super) async fn blob_next(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let _visit = core.keep_interruptible(&inv.cancel);
    let (order, line, tip) = core.update(|cx| begin_visit(cx.editor(), &inv))?;
    let (repo, path, rev) = file_of(&core, inv.buffer).await?;
    let Some(rev) = rev else {
        return Err(CmdError::user("You have reached the end of time"));
    };
    if rev == revision::INDEX {
        return visit_file(&core, order, &inv, &repo, &path, line).await;
    }
    let own = if tip.is_some() {
        // A history step is already the commit that changed this path.
        Some(rev)
    } else {
        last_change(&repo, &rev, &path, &inv.cancel).await?
    };
    let Some(own) = own else {
        return visit_file(&core, order, &inv, &repo, &path, line).await;
    };
    let tip = tip.unwrap_or_else(|| CheckoutPath::current(&repo, &path));
    match next_change(&repo, &own, &path, &tip.path, &inv.cancel).await? {
        Some(step) => visit_blob(&core, order, &inv, &repo, &step, tip, line).await,
        None => visit_file(&core, order, &inv, &repo, &path, line).await,
    }
}

async fn visit_file(
    core: &AsyncCx,
    order: VisitOrder,
    inv: &Invocation,
    repo: &RepoHandle,
    path: &RepoPath,
    line: u32,
) -> CmdResult {
    let file = path.under(&repo.paths().worktree);
    let b = ned_core::files::visit::find_noselect(core, &file, &inv.cancel).await?;
    show_at(core, order, inv, b, line)
}

fn show_at(core: &AsyncCx, order: VisitOrder, inv: &Invocation, b: BufferId, line: u32) -> CmdResult {
    core.update(|cx| {
        inv.cancel.check()?;
        order.check(cx.editor())?;
        if cx
            .editor()
            .views
            .get(inv.view)
            .is_none_or(|v| v.buffer != inv.buffer)
        {
            return Err(CmdError::Cancelled);
        }
        ops::show(cx.editor(), inv.view, b).map_err(|e| CmdError::user(e.to_string()))?;
        cx.editor().flush(b);
        let at = cx
            .editor()
            .buffers
            .get(b)
            .map(|buffer| buffer.text().line_range(line).start)
            .unwrap_or(0);
        set_point(cx, inv, at)
    })?
}

pub(super) async fn blob_visit_file(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let _visit = core.keep_interruptible(&inv.cancel);
    let (order, line, tip) = core.update(|cx| begin_visit(cx.editor(), &inv))?;
    let (repo, path, rev) = file_of(&core, inv.buffer).await?;
    let tip = match (&tip, &rev) {
        (Some(tip), Some(rev))
            if next_change(&repo, rev, &path, &tip.path, &inv.cancel)
                .await?
                .is_some() =>
        {
            &tip.path
        }
        _ => &path,
    };
    let paths = (&path, tip);
    let line = match rev {
        Some(rev) => {
            revision::line_at(&repo, &rev, revision::WORKTREE, paths, line, inv.cancel.clone()).await
        }
        None => line,
    };
    visit_file(&core, order, &inv, &repo, tip, line).await
}

pub(super) fn not_blob(ctx: &KeyCtx<'_>) -> bool {
    !is_blob(ctx.editor(), ctx.buffer())
}

pub(super) fn blob(ctx: &KeyCtx<'_>) -> bool {
    is_blob(ctx.editor(), ctx.buffer())
}

pub(super) fn committed_blob(ctx: &KeyCtx<'_>) -> bool {
    blob(ctx) && revision::blob_request(ctx.editor(), ctx.buffer()).is_some_and(|rev| rev != revision::INDEX)
}

pub(super) fn blaming(ctx: &KeyCtx<'_>) -> bool {
    crate::blame::is_blaming(ctx.editor(), ctx.buffer())
}

/// Both layout predicates are for user bindings only.
pub(super) fn side_by_side_key(ctx: &KeyCtx<'_>) -> bool {
    in_place(ctx.editor(), ctx.buffer())
}

pub(super) fn not_side_by_side_key(ctx: &KeyCtx<'_>) -> bool {
    !in_place(ctx.editor(), ctx.buffer())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_history_names_the_file_of_each_commit_byte_for_byte() {
        let out = b"8a53e4d0 8a53\0\nnew \xff.txt\x00f3b3fb70 f3b3\x00056040f0 0560\0\nold\nname\0";
        let step = |oid: &str, short: &str, file| Step {
            oid: oid.into(),
            short: short.into(),
            file,
        };
        assert_eq!(
            parse_history(out),
            [
                step("8a53e4d0", "8a53", RepoPath::from_bytes(b"new \xff.txt")),
                step("056040f0", "0560", RepoPath::from("old\nname")),
            ],
            "a commit without the file is left out"
        );
    }
}
