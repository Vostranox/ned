// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Merge commands and conflict resolution from Git buffers.

use std::ops::Range;
use std::path::Path;

use ned_base::{BufferId, CancelToken, ItemKey, Pos, Prio, Version};
use ned_core::command::Args;
use ned_core::command::StaticPlace;
use ned_core::compare::markers::{self, Block as Conflict};
use ned_core::files::save::EditedFile;
use ned_core::files::visit;
use ned_core::keymap::map::{Predicate, define_predicate};
use ned_core::redisplay::modeline::RunningActivity;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Cx, Editor, Handler, Invocation};
use ned_git::RepoHandle;
use ned_git::parse::diff::LineKind;
use ned_git::parse::quoted_path::RepoPath;
use ned_git::parse::sequencer::SequenceKind;
use ned_git::repo::class::Classes;
use ned_text::{Assoc, Text};

use crate::AsyncRun;
use crate::branch::{self, RefNames, ref_names};
use crate::menus::RefInput;
use crate::menus::{self, args_of, choose_ref, confirm, read_git, repository, run_git};
use crate::safety::{self, Head, Plan, run_git_if};
use crate::sections::{self, HunkPart, SectionData, What};
use crate::side_by_side;
use crate::{diff_buffer, rebase};

const MENU: &str = "git.merge";

const MERGE: Classes = Classes::INDEX.union(Classes::WORKTREE).union(Classes::REFS);

fn version_at(c: &Conflict, line: u32) -> Option<Keep> {
    if c.upper().contains(&line) {
        Some(Keep::Upper)
    } else if c.base_lines().is_some_and(|b| b.contains(&line)) {
        Some(Keep::Base)
    } else if c.lower().contains(&line) {
        Some(Keep::Lower)
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Keep {
    Upper,
    Lower,
    Base,
    /// The version point is in.
    Current,
    /// Upper then lower, omitting the base.
    Both,
    All,
}

fn conflicts(text: &str, width: usize) -> Vec<Conflict> {
    markers::scan(text, width).blocks
}

/// Resolve `Keep::Current` before calling.
fn kept(c: &Conflict, keep: Keep) -> Vec<Range<u32>> {
    match keep {
        Keep::Upper | Keep::Current => vec![c.upper()],
        Keep::Lower => vec![c.lower()],
        Keep::Base => c.base_lines().into_iter().collect(),
        Keep::Both => vec![c.upper(), c.lower()],
        Keep::All => [Some(c.upper()), c.base_lines(), Some(c.lower())]
            .into_iter()
            .flatten()
            .collect(),
    }
}

/// `c` must match the current buffer. Commit the edit immediately so a save sees it.
pub(crate) fn resolve_conflict(
    cx: &mut Cx<'_>,
    b: BufferId,
    c: &Conflict,
    keep: Keep,
) -> Result<Resolution, CmdError> {
    if keep == Keep::Base && c.base.is_none() {
        return Err(CmdError::user("This conflict has no base version"));
    }
    replace_conflict(cx, b, c, |text| {
        kept(c, keep)
            .into_iter()
            .map(|lines| version(text, lines))
            .collect()
    })
}

fn version(text: &Text, lines: Range<u32>) -> String {
    text.slice(side_by_side::line_span(text, lines))
        .to_cow()
        .into_owned()
}

fn replace_conflict(
    cx: &mut Cx<'_>,
    b: BufferId,
    c: &Conflict,
    with: impl FnOnce(&Text) -> String,
) -> Result<Resolution, CmdError> {
    let (text, clean) = cx
        .editor()
        .buffers
        .get(b)
        .map(|buffer| {
            let clean = (!buffer.modified()).then(|| buffer.saved_version()).flatten();
            (buffer.text().clone(), clean)
        })
        .ok_or_else(|| CmdError::user("The file's buffer is gone"))?;
    let with = with(&text);
    let span = side_by_side::line_span(&text, c.start..c.end + 1);
    let conflict = version(&text, c.start..c.end + 1);
    cx.edit(b)
        .and_then(|mut tx| tx.replace(span.clone(), &with))
        .map_err(|err| CmdError::user(err.to_string()))?;
    ned_core::edit::commit::commit_buffer(cx, b);
    let version = cx
        .editor()
        .buffers
        .get(b)
        .map(|buffer| buffer.version())
        .ok_or_else(|| CmdError::user("The file's buffer is gone"))?;
    Ok(Resolution {
        at: span.start..span.start + with.len(),
        with,
        conflict,
        version,
        clean,
    })
}

pub(crate) struct Resolution {
    /// Map this range from the version just after resolution when undoing a cancelled save.
    at: Range<Pos>,
    with: String,
    conflict: String,
    version: Version,
    /// The saved version, when the buffer was unmodified before the edit.
    clean: Option<Version>,
}

impl Resolution {
    /// Puts the conflict back only in the original file and only over the exact text kept.
    /// Edits elsewhere stay. A clean buffer with no later edits becomes clean again.
    fn take_back(&self, cx: &mut Cx<'_>, file: &EditedFile) {
        let b = file.buffer;
        let ed = cx.editor();
        ed.flush(b);
        let Some(buffer) = ed.buffers.get(b).filter(|b| file.still_visits(b)) else {
            return;
        };
        let changes = buffer.changes();
        let (Some(start), Some(end)) = (
            changes.map(self.version, self.at.start, Assoc::After),
            changes.map(self.version, self.at.end, Assoc::Before),
        ) else {
            return;
        };
        if end < start || buffer.text().slice(start..end).to_cow() != self.with {
            return;
        }
        let unchanged = buffer.version() == self.version;
        if cx
            .edit(b)
            .and_then(|mut tx| tx.replace(start..end, &self.conflict))
            .is_err()
        {
            return;
        }
        ned_core::edit::commit::commit_buffer(cx, b);
        if let Some(buffer) = cx.editor().buffers.get_mut(b)
            && unchanged
            && self.clean.is_some()
            && buffer.saved_version() == self.clean
        {
            buffer.set_unmodified();
        }
    }
}

fn conflict_at(found: &[Conflict], line: u32) -> Option<&Conflict> {
    found.iter().find(|c| (c.start..=c.end).contains(&line))
}

#[derive(Debug)]
struct Place {
    file: RepoPath,
    /// The line of the file at point (0-based). A hunk heading stands for the hunk's first line.
    line: u32,
    /// `shown` starts at `first`. Non-UTF-8 lines may decode differently in the file buffer.
    first: u32,
    shown: Vec<Option<String>>,
}

impl Place {
    fn at(ed: &Editor, b: BufferId, head: Pos) -> Result<Place, CmdError> {
        let nowhere = || CmdError::user("No conflicted file here");
        sections::value_at(ed, b, head)
            .and_then(|value| value.file)
            .ok_or_else(nowhere)?;
        let (key, data) = sections::data_at(ed, b, head).ok_or_else(nowhere)?;
        Self::in_hunk(ed, b, head, key, &data).ok_or_else(|| CmdError::user("Point is not in a conflict"))
    }

    fn in_hunk(ed: &Editor, b: BufferId, head: Pos, key: ItemKey, data: &SectionData) -> Option<Place> {
        let What::Hunk {
            change,
            file,
            part: HunkPart::Hunk(n),
        } = data.what
        else {
            return None;
        };
        let diff = sections::diff_of(&data.snapshot, change)?.files.get(file)?;
        let hunk = diff.hunks.get(n)?;
        let buffer = ed.buffers.get(b)?;
        let text = buffer.text();
        let heading = text.line_of(buffer.items.range(key)?.start);
        let into = text.line_of(head).saturating_sub(heading + 1) as usize;
        let columns = diff.prefix_columns(hunk);
        let mut above = 0;
        let mut shown = Vec::new();
        for (row, line) in diff.hunk_lines(hunk).enumerate() {
            if line.kind == LineKind::NoNewline
                || line.text.get(..columns).unwrap_or_default().contains(&b'-')
            {
                continue;
            }
            above += u32::from(row < into);
            shown.push(
                std::str::from_utf8(line.code)
                    .ok()
                    .map(|code| code.strip_suffix('\r').unwrap_or(code).to_owned()),
            );
        }
        let first = hunk.new.0.saturating_sub(1);
        Some(Place {
            file: diff.path.clone(),
            line: first + above,
            first,
            shown,
        })
    }

    fn shows(&self, text: &str, c: &Conflict) -> bool {
        let lines = text.lines().skip(c.start as usize);
        lines.zip(c.start..=c.end).all(|(line, n)| {
            let shown = n
                .checked_sub(self.first)
                .and_then(|at| self.shown.get(at as usize)?.as_deref());
            shown.is_none_or(|shown| shown == line)
        })
    }
}

/// Refuse unsaved changes because the hunk may be stale and saving would write unrelated edits.
/// If the save is interrupted, undo just the resolution.
async fn keep_conflict(core: AsyncCx, inv: Invocation, keep: Keep) -> CmdResult {
    let repo = menus::current_repository(&core, &inv).await?;
    let place = core.update(|cx| {
        let (b, head) = sections::point_in(cx, &inv)?;
        Place::at(cx.editor(), b, head)
    })??;
    let path = place.file.under(&repo.paths().worktree);
    // Keep the command interruptible after it goes into the background. Saving has its own interrupt.
    let opening = RunningActivity::begin(
        &core,
        "git.conflict",
        format!("Opening {}", ned_platform::path::shown(&path)),
    )?;
    let (opened, width) = futures_util::join!(
        visit::find_unshown_owned(&core, &path, &inv.cancel),
        ned_core::compare::base::file_marker_size(&core, &path, &inv.cancel)
    );
    let (b, created) = opened?;
    let resolved = keep_in(&core, &inv, b, &path, place, keep, width.unwrap_or(7)).await;
    drop(opening);
    let result = match resolved {
        Ok((resolution, file)) => {
            let saved = file.clone().save(&core, &inv.cancel).await;
            if matches!(saved, Err(CmdError::Cancelled | CmdError::Quit)) {
                core.update(|cx| resolution.take_back(cx, &file))?;
            }
            saved.map(drop)
        }
        Err(err) => Err(err),
    };
    if created {
        core.update(|cx| visit::close_unused(cx.editor(), b))?;
    }
    result
}

async fn keep_in(
    core: &AsyncCx,
    inv: &Invocation,
    b: BufferId,
    path: &Path,
    place: Place,
    keep: Keep,
    width: usize,
) -> Result<(Resolution, EditedFile), CmdError> {
    let (text, mut file, modified) = core
        .update(|cx| {
            let ed = cx.editor();
            ed.flush(b);
            let buffer = ed.buffers.get(b)?;
            Some((buffer.text().clone(), EditedFile::of(buffer)?, buffer.modified()))
        })?
        .ok_or_else(|| CmdError::user("The file's buffer is gone"))?;
    if modified {
        return Err(CmdError::UserLiteral(
            format!(
                "{} has unsaved changes: save or undo them first",
                place.file.label()
            )
            .into(),
        ));
    }
    file.include(path);
    let line = place.line;
    let cpu = core.services().cpu.clone();
    let (c, shown) = cpu
        .run(Prio::Interactive, CancelToken::detached(), move |_| {
            let text = text.slice(0..text.len()).to_cow();
            let c = *conflict_at(&conflicts(&text, width), place.line)?;
            Some((c, place.shows(&text, &c)))
        })
        .await
        .map_err(|_| CmdError::Cancelled)?
        .ok_or_else(|| CmdError::user("Point is not in a conflict"))?;
    if !shown {
        return Err(CmdError::user("The file changed meanwhile: try again"));
    }
    let keep = match keep {
        Keep::Current => version_at(&c, line)
            .ok_or_else(|| CmdError::user("Point is not inside a version of the conflict"))?,
        keep => keep,
    };
    file.check_names(core, &inv.cancel).await?;
    core.update(|cx| {
        inv.cancel.check()?;
        let ed = cx.editor();
        ed.flush(b);
        if !ed.buffers.get(b).is_some_and(|b| file.current(b)) {
            return Err(CmdError::user("The file changed meanwhile: try again"));
        }
        let resolution = resolve_conflict(cx, b, &c, keep)?;
        file.version = resolution.version;
        Ok((resolution, file))
    })?
}

fn merge_args(core: &AsyncCx, inv: &Invocation) -> Result<Vec<String>, CmdError> {
    args_of(core, inv, MENU)
}

async fn read_rev(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    prompt: &str,
) -> Result<String, CmdError> {
    let names = ref_names(repo).await?;
    let candidates = names.revisions(false);
    choose_ref(core, inv, prompt, &candidates, None, RefInput::Revision).await
}

pub(crate) async fn read_local(
    core: &AsyncCx,
    inv: &Invocation,
    names: &RefNames,
    prompt: &str,
    default: Option<&str>,
) -> Result<String, CmdError> {
    let others: Vec<String> = names
        .local
        .iter()
        .filter(|b| names.current.as_ref() != Some(b) && *b != "-")
        .cloned()
        .collect();
    let default = default.filter(|name| others.iter().any(|branch| branch == name));
    choose_ref(core, inv, prompt, &others, default, RefInput::AnyLocalBranch).await
}

async fn is_merging(repo: &RepoHandle) -> Result<bool, CmdError> {
    Ok(rebase::sequence_kind(repo).await? == Some(SequenceKind::Merge))
}

async fn not_merging(repo: &RepoHandle) -> CmdResult {
    if is_merging(repo).await? {
        return Err(CmdError::user("A merge is in progress"));
    }
    Ok(())
}

async fn merge_assert(core: &AsyncCx, inv: &Invocation, repo: &RepoHandle) -> CmdResult {
    let status = read_git(
        repo,
        &[
            "status",
            "--porcelain",
            "--untracked-files=no",
            "--ignore-submodules",
        ],
    )
    .await?;
    if !status.trim().is_empty()
        && !confirm(core, inv, "Merging with dirty worktree is risky.  Continue? ").await?
    {
        return Err(CmdError::user("Abort"));
    }
    Ok(())
}

/// A fast-forward bypasses both the message editor and the pre-commit stop.
pub(crate) fn stop_args(mut args: Vec<String>) -> Option<Vec<String>> {
    if args.iter().any(|a| a == "--ff-only") {
        return None;
    }
    if !args.iter().any(|a| a == "--no-ff") {
        args.insert(0, "--no-ff".to_owned());
    }
    Some(args)
}

fn merge_argv(flags: &[&str], args: Vec<String>, rev: &str) -> Vec<String> {
    let mut argv: Vec<String> = vec!["merge".to_owned()];
    argv.extend(flags.iter().map(|f| (*f).to_owned()));
    for arg in args {
        if !argv.contains(&arg) && !(arg == "--no-ff" && flags.contains(&"--squash")) {
            argv.push(arg);
        }
    }
    argv.push(rev.to_owned());
    argv
}

async fn merge_rev(core: AsyncCx, inv: Invocation, flag: &str) -> CmdResult {
    let mut args = merge_args(&core, &inv)?;
    if flag != "--no-edit" {
        args = stop_args(args).ok_or(CmdError::Cancelled)?;
    }
    let repo = repository(&core, &inv).await?;
    not_merging(&repo).await?;
    let rev = read_rev(&core, &inv, &repo, "Merge").await?;
    merge_assert(&core, &inv, &repo).await?;
    let argv = merge_argv(&[flag], args, &rev);
    if flag == "--edit" {
        rebase::run_with_editor(&core, &repo, MERGE, &argv).await
    } else {
        run_git(&core, &repo, MERGE, &argv).await.map(drop)
    }
}

/// Squash is available from both Merge and Cherry-pick.
async fn merge_squash(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    not_merging(&repo).await?;
    let rev = read_rev(&core, &inv, &repo, "Squash").await?;
    merge_assert(&core, &inv, &repo).await?;
    let plan = Plan::new("nothing was merged").replay(&core, Some(&rev), &[], false);
    let flags = ["--squash", "--no-overwrite-ignore"];
    let args = merge_argv(&flags, merge_args(&core, &inv)?, &rev);
    run_git_if(&core, &repo, MERGE, &args, plan).await.map(drop)
}

async fn main_branch(repo: &RepoHandle, names: &RefNames) -> Option<String> {
    let default = read_git(repo, &["config", "--get", "init.defaultBranch"])
        .await
        .map(|out| out.trim().to_owned())
        .unwrap_or_default();
    std::iter::once(default.as_str())
        .chain(["main", "master", "trunk", "development"])
        .find(|name| !name.is_empty() && names.local.iter().any(|b| b == name))
        .map(str::to_owned)
}

async fn local_upstream(repo: &RepoHandle, branch: &str) -> Option<String> {
    let get = |key: String| async move {
        read_git(repo, &["config", "--get", &key])
            .await
            .map(|out| out.trim().to_owned())
            .ok()
    };
    if get(format!("branch.{branch}.remote")).await.as_deref() != Some(".") {
        return None;
    }
    get(format!("branch.{branch}.merge"))
        .await?
        .strip_prefix("refs/heads/")
        .map(str::to_owned)
}

async fn confirm_main(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    names: &RefNames,
    branch: &str,
) -> CmdResult {
    let question = format!("Do you really want to merge `{branch}' into another branch? ");
    if main_branch(repo, names).await.as_deref() == Some(branch) && !confirm(core, inv, &question).await? {
        return Err(CmdError::user("Abort"));
    }
    Ok(())
}

/// Only delete the branch if it still points at the merged tip and the destination contains it.
async fn absorb(
    core: &AsyncCx,
    repo: &RepoHandle,
    args: Vec<String>,
    (branch, tip): (&str, &str),
    into: &Head,
    refused: String,
) -> CmdResult {
    let full = format!("refs/heads/{branch}");
    // Git uses this name in the merge message and conflict markers. A tag can shadow the short name.
    let meant = read_git(
        repo,
        &["rev-parse", "--symbolic-full-name", &branch::branch_rev(branch)],
    )
    .await;
    let rev = if meant.is_ok_and(|name| name.trim() == full) {
        branch::branch_rev(branch).into_owned()
    } else {
        format!("heads/{branch}")
    };
    let argv = merge_argv(&["--no-edit"], args, &rev);
    let plan = Plan::new(refused)
        .head(into)
        .names(&full, Some(tip))
        .names(&rev, Some(tip));
    run_git_if(core, repo, MERGE, &argv, plan).await?;
    let has = match &into.branch {
        Some(into) => format!("refs/heads/{into}"),
        None => "HEAD".to_owned(),
    };
    let missing = format!("{branch} is not merged into {}", into.name());
    let plan = Plan::new(format!("{branch} was not deleted"))
        .free(branch, tip)
        .contains(&has, tip, missing);
    branch::force_delete(core, repo, branch, plan).await
}

async fn merge_absorb(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let args = merge_args(&core, &inv)?;
    let repo = repository(&core, &inv).await?;
    not_merging(&repo).await?;
    let (names, head) = branch::refs_and_head(&repo).await?;
    let branch = read_local(&core, &inv, &names, "Absorb branch", None).await?;
    let tip = safety::tip_of(&repo, &format!("refs/heads/{branch}")).await?;
    confirm_main(&core, &inv, &repo, &names, &branch).await?;
    let refused = "nothing was merged".to_owned();
    absorb(&core, &repo, args, (&branch, &tip), &head, refused).await
}

async fn merge_dissolve(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    // A direct invocation can have conflicting saved switches. Check before leaving HEAD.
    let args = merge_args(&core, &inv)?;
    let repo = repository(&core, &inv).await?;
    not_merging(&repo).await?;
    let (names, head) = branch::refs_and_head(&repo).await?;
    let commit = head
        .commit
        .as_deref()
        .ok_or_else(|| CmdError::user("No commit to merge"))?;
    let upstream = match &head.branch {
        Some(branch) => local_upstream(&repo, branch).await,
        None => None,
    };
    let what = head.branch.as_deref().unwrap_or("HEAD");
    let prompt = format!("Merge `{what}' into");
    let target = read_local(&core, &inv, &names, &prompt, upstream.as_deref()).await?;
    let full = format!("refs/heads/{target}");
    let into = Head {
        commit: Some(safety::tip_of(&repo, &full).await?),
        branch: Some(target),
    };
    if let Some(branch) = &head.branch {
        confirm_main(&core, &inv, &repo, &names, branch).await?;
    }
    let argv = branch::switch_local(&repo, into.name()).await?;
    let plan = Plan::new("nothing was merged")
        .head(&head)
        .names(&full, into.commit.as_deref());
    run_git_if(&core, &repo, MERGE, &argv, plan).await?;
    // The switch can carry staged edits to paths identical on both branches.
    let back = Plan::new("the checkout was left alone")
        .index_changes(&core, &repo, safety::IndexUse::Apply)
        .await;
    let refused = format!("{} was checked out and nothing was merged", into.name());
    let result = if let Some(branch) = &head.branch {
        absorb(&core, &repo, args, (branch, commit), &into, refused).await
    } else {
        let argv = merge_argv(&["--no-edit"], args, commit);
        run_git_if(&core, &repo, MERGE, &argv, Plan::new(refused).head(&into))
            .await
            .map(drop)
    };
    if let Err(err) = &result
        && matches!(rebase::sequence_kind(&repo).await, Ok(None))
    {
        let undo = match back {
            Ok((plan, _)) => branch::switch_back(&core, &repo, &into, &head, plan).await,
            Err(error) => Err(error),
        };
        if let Err(undo) = undo {
            return Err(CmdError::UserLiteral(format!("{err}. {undo}").into()));
        }
    }
    result
}

async fn merge_preview(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let rev = read_rev(&core, &inv, &repo, "Preview incoming changes from").await?;
    let query = diff_buffer::range_query(&format!("HEAD...{rev}"));
    core.update(|cx| diff_buffer::open_diff(cx, &repo, diff_buffer::DiffSpec::Query(query)).map(drop))?
}

async fn merge_abort(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    if !is_merging(&repo).await? {
        return Err(CmdError::user("No merge in progress"));
    }
    let plan = Plan::to_abort(&core, &repo, "MERGE_HEAD").await?;
    if !confirm(&core, &inv, "Abort merge? ").await? {
        return Err(CmdError::user("Abort"));
    }
    run_git_if(&core, &repo, MERGE, &["merge", "--abort"], plan)
        .await
        .map(drop)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    define_predicate(
        reg,
        "git.unmerged",
        Predicate::Key(|ctx| {
            sections::repo_of(ctx.editor(), ctx.buffer()).is_some_and(|repo| {
                let snapshot = repo.snapshot();
                let status = ned_git::Scopes::STATUS;
                snapshot.rows_ready(status)
                    && !(snapshot.pending | snapshot.stale).contains(status)
                    && snapshot.status.unmerged().next().is_some()
            })
        }),
    )?;
    define_predicate(
        reg,
        "git.merge_ff_only",
        Predicate::Key(|ctx| {
            ned_core::menu::top(ctx.editor()).is_some_and(|m| m.args.iter().any(|a| &**a == "--ff-only"))
        }),
    )?;
    let commands: [(&str, StaticPlace, &str, AsyncRun); 15] = [
        (
            MENU,
            StaticPlace::Anywhere,
            "Show the merge menu: merge, squash, absorb, preview; commit or abort a merge.",
            |c, i, _| Box::pin(async move { menus::open(&c, &i, MENU).await }),
        ),
        (
            "git.merge_plain",
            StaticPlace::Anywhere,
            "Merge a branch or commit. The revision defaults to the ref or commit at point.",
            |c, i, _| Box::pin(merge_rev(c, i, "--no-edit")),
        ),
        (
            "git.merge_editmsg",
            StaticPlace::Anywhere,
            "Merge a branch or commit, editing the message. The revision defaults to the ref or commit at point.",
            |c, i, _| Box::pin(merge_rev(c, i, "--edit")),
        ),
        (
            "git.merge_nocommit",
            StaticPlace::Anywhere,
            "Merge a branch or commit without committing. The revision defaults to the ref or commit at point.",
            |c, i, _| Box::pin(merge_rev(c, i, "--no-commit")),
        ),
        (
            "git.merge_absorb",
            StaticPlace::Anywhere,
            "Merge a local branch into the current one, then delete it. The branch defaults to the branch at point.",
            |c, i, a| Box::pin(merge_absorb(c, i, a)),
        ),
        (
            "git.merge_dissolve",
            StaticPlace::Anywhere,
            "Merge the current branch into another, then delete it. The branch defaults to the branch at point.",
            |c, i, a| Box::pin(merge_dissolve(c, i, a)),
        ),
        (
            "git.merge_preview",
            StaticPlace::Anywhere,
            "Show changes on the incoming side since the merge base, independent of merge options. \
             The revision defaults to the ref or commit at point.",
            |c, i, a| Box::pin(merge_preview(c, i, a)),
        ),
        (
            "git.merge_squash",
            StaticPlace::Anywhere,
            "Squash a branch or commit into the current branch, uncommitted. The revision defaults to the ref \
             or commit at point.",
            |c, i, a| Box::pin(merge_squash(c, i, a)),
        ),
        (
            "git.merge_abort",
            StaticPlace::Anywhere,
            "Abort the merge in progress.",
            |c, i, a| Box::pin(merge_abort(c, i, a)),
        ),
        (
            "git.conflict_keep_upper",
            StaticPlace::Modes(&["git-page"]),
            "In a git buffer (`git.status_dwim`): keep the upper version (ours) of the conflict at point.",
            |c, i, _| Box::pin(keep_conflict(c, i, Keep::Upper)),
        ),
        (
            "git.conflict_keep_lower",
            StaticPlace::Modes(&["git-page"]),
            "In a git buffer (`git.status_dwim`): keep the lower version (theirs) of the conflict at point.",
            |c, i, _| Box::pin(keep_conflict(c, i, Keep::Lower)),
        ),
        (
            "git.conflict_keep_base",
            StaticPlace::Modes(&["git-page"]),
            "In a git buffer (`git.status_dwim`): keep the base version of the conflict at point.",
            |c, i, _| Box::pin(keep_conflict(c, i, Keep::Base)),
        ),
        (
            "git.conflict_keep_current",
            StaticPlace::Modes(&["git-page"]),
            "In a git buffer (`git.status_dwim`): keep the version of the conflict point is in.",
            |c, i, _| Box::pin(keep_conflict(c, i, Keep::Current)),
        ),
        (
            "git.conflict_keep_both",
            StaticPlace::Modes(&["git-page"]),
            "In a git buffer (`git.status_dwim`): keep the upper version (ours), then the lower one \
             (theirs), of the conflict at point, without the base (the file conflict menu's `\\<menu:conflict>\\[conflict.keep_both]`).",
            |c, i, _| Box::pin(keep_conflict(c, i, Keep::Both)),
        ),
        (
            "git.conflict_keep_all",
            StaticPlace::Modes(&["git-page"]),
            "In a git buffer (`git.status_dwim`): keep every version of the conflict at point.",
            |c, i, _| Box::pin(keep_conflict(c, i, Keep::All)),
        ),
    ];
    for (name, place, doc, run) in commands {
        reg.command(CommandDef::at(place, name, doc, Handler::Async(run)))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TWO: &str = "a\n<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> topic\nb\n\
                       <<<<<<< HEAD\nx\n||||||| base\ny\n=======\nz\n>>>>>>> topic\n";

    #[test]
    fn markers_need_the_configured_width_and_a_complete_block() {
        assert!(conflicts("<<<<<<< HEAD\nx\n========\ny\n>>>>>>> side\n", 7).is_empty());
        let text = "<<<<<<< HEAD\nours\n======= Section\nmore\n=======\ntheirs\n>>>>>>> topic\n";
        assert_eq!(conflicts(text, 7)[0].upper(), 1..4);
        assert_eq!(conflicts("<<< HEAD\nx\n===\ny\n>>> side\n", 3).len(), 1);
        assert!(conflicts("<<<<<< HEAD\nx\n=======\ny\n>>>>>>> side\n", 7).is_empty());
        assert!(conflicts("<<<<<<< HEAD\nx\n=======\ny\n", 7).is_empty());
    }

    #[test]
    fn ambiguous_separators_leave_the_conflict_intact() {
        let text = "<<<<<<< HEAD\nHeading\n=======\nmore\n=======\ntheirs\n>>>>>>> topic\n";
        assert!(conflicts(text, 7).is_empty());
        assert_eq!(conflicts(&format!("{text}{TWO}"), 7).len(), 2);
    }

    #[test]
    fn a_conflict_that_moved_or_changed_is_not_the_one_shown() {
        let shown = |lines: &str| Place {
            file: RepoPath::from("a.txt"),
            line: 12,
            first: 6,
            shown: lines.lines().map(|line| Some(line.to_owned())).collect(),
        };
        let second = conflicts(TWO, 7)[1];
        let hunk: String = TWO.split_inclusive('\n').skip(6).collect();
        assert!(shown(&hunk).shows(TWO, &second));
        assert!(shown(&hunk).shows(&TWO.replace("z\n", "z\r\n"), &second));
        assert!(!shown(&hunk.replace("=======\n", "======= \n")).shows(TWO, &second));
        assert!(!shown(&hunk).shows(&TWO.replace("z\n", "Z\n"), &second), "edited");
        let moved = TWO.replacen("a\n", "a\nb\nc\nd\ne\nf\ng\n", 1);
        let first = *conflict_at(&conflicts(&moved, 7), 9).expect("the first conflict, six lines down");
        assert!(
            !shown(&hunk).shows(&moved, &first),
            "another conflict in its place"
        );
        let mut bytes = shown(&hunk);
        bytes.shown[6] = None;
        assert!(bytes.shows(TWO, &second), "a line git shows in another encoding");
    }

    #[test]
    fn merge_keeps_strategy_and_emits_a_required_switch_once() {
        let args = vec!["--no-ff".to_owned(), "--strategy=ours".to_owned()];
        assert_eq!(
            merge_argv(&["--no-commit", "--no-ff"], args, "o"),
            ["merge", "--no-commit", "--no-ff", "--strategy=ours", "o"]
        );
    }

    #[test]
    fn merge_stops_require_a_merge_commit() {
        assert_eq!(stop_args(vec![]), Some(vec!["--no-ff".into()]));
        assert_eq!(stop_args(vec!["--no-ff".into()]), Some(vec!["--no-ff".into()]));
        assert_eq!(stop_args(vec!["--ff-only".into()]), None);
        for command in ["git.merge_editmsg", "git.merge_nocommit"] {
            assert!(crate::git_lines::lines(command, &["--ff-only".into()]).is_none());
        }
    }

    #[test]
    fn squash_keeps_strategy_options() {
        let strategy = "--strategy-option=theirs";
        for policy in ["--no-ff", "--ff-only"] {
            let args = vec![policy.to_owned(), strategy.to_owned()];
            let argv = merge_argv(&["--squash", "--no-overwrite-ignore"], args.clone(), "REV");
            assert!(argv.iter().any(|a| a == strategy));
            assert_eq!(argv.contains(&policy.to_owned()), policy == "--ff-only");
            assert_eq!(
                crate::git_lines::lines("git.merge_squash", &args),
                Some(vec![format!("git {}", argv.join(" "))])
            );
        }
    }
}
