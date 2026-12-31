// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `git.apply_3way` can update the index even though the target is the work tree.

use std::ffi::OsString;
use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, CancelToken, Pos, Prio, ViewId};
use ned_core::command::Args;
use ned_core::list::index::Item;
use ned_core::menu;
use ned_core::section::section_at;
use ned_core::{AsyncCx, CmdError, CmdResult, Editor, Invocation};
use ned_git::cli::{Input, Invocation as GitInvocation};
use ned_git::diff_model::{DiffModel, DiffSource, numbered_lines};
use ned_git::ops::{ApplyTarget as GitApplyTarget, Conflicts, DiffQuery};
use ned_git::parse::diff::{DiffSet, FileDiff, LineKind, named_files};
use ned_git::patch::RegionLines;
use ned_git::{ApplyArgs, PatchBuilder, PatchError, RepoHandle, WriteOp};
use rustc_hash::FxHashSet;
use tokio_util::bytes::Bytes;

use super::jump::point_of;
use crate::apply::PatchOf;
use crate::diff_buffer::{FileStat, ModelItem, Part, PatchHunk};
use crate::menus::{self, repository};
use crate::process_buffer::{self, GitRun};
use crate::revision::{self, Rev};
use crate::safety::Plan;
use crate::sections::{self, Change, HunkPart, What};
use crate::selection;
use crate::split;
use crate::suffixes::{active_region, region_lines};

enum ApplyTarget {
    InWorktree,
    Staged,
    Untracked,
    Patch(PatchSource, ApplyArgs),
}

enum PatchSource {
    Ready(Bytes),
    Trace {
        oid: Arc<str>,
        shown: Arc<DiffSet>,
        file: usize,
        hunks: Vec<(usize, RegionLines)>,
    },
}

fn options(args: &[OsString]) -> impl Iterator<Item = &str> {
    args.iter().take_while(|a| *a != "--").filter_map(|a| a.to_str())
}

pub(crate) fn diff_context(args: &[OsString]) -> Option<u32> {
    options(args)
        .filter_map(|a| a.strip_prefix("--unified=").or_else(|| a.strip_prefix("-U")))
        .last()
        .and_then(|n| n.parse().ok())
}

/// A diff that ignored whitespace can have mismatched context, so apply it with `-C0`.
pub(crate) fn apply_args(args: &[OsString], three_way: bool) -> ApplyArgs {
    let context = diff_context(args).unwrap_or(3);
    let ignore_whitespace =
        options(args).any(|a| matches!(a, "-w" | "-b" | "--ignore-all-space" | "--ignore-space-change"));
    ApplyArgs {
        target: GitApplyTarget::Worktree,
        reverse: false,
        conflicts: if three_way {
            Conflicts::ThreeWay
        } else {
            Conflicts::Fail
        },
        context,
        ignore_whitespace,
    }
}

enum Selection {
    File,
    Part(HunkPart),
    Lines(Vec<(usize, RegionLines)>),
}

fn region_selection(
    ed: &Editor,
    b: BufferId,
    view: ViewId,
    region: Range<Pos>,
    part: impl Fn(&Item) -> Option<Part>,
) -> Option<Vec<(usize, Selection)>> {
    let buffer = ed.buffers.get(b)?;
    let text = buffer.text();
    let (first, last) = region_lines(text, &region);
    let (key, _) = section_at(ed, b, region.start)?;
    let item = buffer.items.get(key)?;
    let start = part(item)?;
    let range = buffer.items.range(key)?;
    let heading = first == text.line_of(range.start);
    let files = heading && matches!(start, Part::Stat { .. } | Part::File { .. });
    let items = std::iter::once((key, range, item)).chain(buffer.items.iter_after(key));
    let mut seen = FxHashSet::default();
    let mut selected = Vec::new();
    for (key, range, row) in items.take_while(|(_, r, _)| r.start < region.end) {
        match part(row)? {
            // The stat and the patch list the files separately, each starting at zero.
            Part::File { file } | Part::Stat { file } if files && seen.insert(file) => {
                selected.push((file, Selection::File));
            }
            Part::Hunk {
                file,
                part: HunkPart::Hunk(hunk),
            } if !files => {
                let header = text.line_of(range.start);
                let lines = if heading && item.parent == row.parent {
                    RegionLines::Body(0..u32::MAX)
                } else {
                    let end = last.min(text.line_of(range.end.saturating_sub(1)));
                    let lines = first.saturating_sub(header + 1)..end.saturating_sub(header);
                    split::region_lines(ed, b, view, key, &region, lines)
                };
                if let Some((index, Selection::Lines(hunks))) = selected.last_mut()
                    && *index == file
                {
                    hunks.push((hunk, lines));
                } else {
                    selected.push((file, Selection::Lines(vec![(hunk, lines)])));
                }
            }
            Part::Hunk { file, part } if !files => selected.push((file, Selection::Part(part))),
            _ => {}
        }
    }
    Some(selected)
}

fn selected_patch(model: &DiffModel, selected: &[(usize, Selection)]) -> Result<Bytes, CmdError> {
    let progress = model.progress();
    if !progress.done {
        return Err(CmdError::user(sections::DIFF_LOADING));
    }
    if let Some(error) = model.error() {
        return Err(CmdError::UserLiteral(error));
    }
    if !progress.succeeded {
        return Err(CmdError::Cancelled);
    }
    let mut patch = Vec::new();
    let mut empty = PatchError::NoChange;
    for (file, selection) in selected {
        let file = model
            .file(*file)
            .ok_or_else(|| CmdError::user("Nothing to apply here"))?;
        let set = DiffSet {
            files: vec![file.diff().clone()],
            truncated: model.truncated(),
        };
        let builder = PatchBuilder::new(&set);
        let piece = match selection {
            Selection::File => builder.files(&[0]),
            Selection::Part(part) => PatchOf::Part(0, *part).build(&builder, false),
            Selection::Lines(hunks) => builder.regions(0, hunks.iter().map(|(i, lines)| (*i, lines)), false),
        };
        match piece {
            Ok(bytes) => patch.extend_from_slice(&bytes),
            Err(PatchError::NoChange) => {}
            Err(err @ PatchError::NoChangeOnSide { .. }) => empty = err,
            Err(err) => return Err(CmdError::user(err.to_string())),
        }
    }
    if patch.is_empty() {
        Err(CmdError::user(empty.to_string()))
    } else {
        Ok(Bytes::from(patch))
    }
}

fn apply_target(ed: &Editor, inv: &Invocation, three_way: bool) -> Result<ApplyTarget, CmdError> {
    let (b, at) = point_of(ed, inv).ok_or_else(|| CmdError::user("No buffer"))?;
    let buffer = ed.buffers.get(b).ok_or_else(|| CmdError::user("No buffer"))?;
    // Resolve the section and its model inside the selection, even at the next heading.
    let (at, region) = match active_region(ed, inv) {
        Some((_, r)) if selection::single_heading(buffer, &r).is_some() => (r.start, None),
        Some((_, r)) => (r.start, Some(r)),
        None => (at, None),
    };
    let nothing = || CmdError::user("Nothing to apply here");
    let (key, section) = section_at(ed, b, at).ok_or_else(nothing)?;
    let item = buffer.items.get(key).ok_or_else(nothing)?;
    let model = ModelItem::of(ed, b, item);
    if model.is_none()
        && let Some((_, data)) = sections::data_at(ed, b, at)
    {
        return match data.what {
            What::Untracked(_) | What::List(Change::Untracked) => Ok(ApplyTarget::Untracked),
            What::File { change, .. } | What::Hunk { change, .. } | What::List(change)
                if change != Change::Untracked =>
            {
                Ok(if change == Change::Staged {
                    ApplyTarget::Staged
                } else {
                    ApplyTarget::InWorktree
                })
            }
            _ => Err(nothing()),
        };
    }
    // A line log carries the displayed selection, but may omit all surrounding context.
    let first_hunk = || {
        let child = buffer.items.get(*section.children.first()?)?;
        FileStat::of(item).and(PatchHunk::of(child))
    };
    if let Some(hunk) = PatchHunk::of(item).or_else(first_hunk) {
        let (_, oid) = crate::diff_buffer::plain_side(ed, b, key, false).ok_or_else(nothing)?;
        let whole = |i| (i, RegionLines::Body(0..u32::MAX));
        let hunks = if let Some(r) = region {
            let parts = region_selection(ed, b, inv.view, r, |item| {
                let other = PatchHunk::of(item)?;
                (other.file == hunk.file && Arc::ptr_eq(&other.diff, &hunk.diff)).then_some(Part::Hunk {
                    file: other.file,
                    part: HunkPart::Hunk(other.hunk),
                })
            })
            .ok_or_else(nothing)?;
            let [(_, Selection::Lines(lines))]: [_; 1] = parts.try_into().map_err(|_| nothing())? else {
                return Err(nothing());
            };
            lines
        } else if FileStat::of(item).is_some() {
            (0..hunk.diff.files[hunk.file].hunks.len()).map(whole).collect()
        } else {
            vec![whole(hunk.hunk)]
        };
        let source = PatchSource::Trace {
            oid,
            shown: Arc::clone(&hunk.diff),
            file: hunk.file,
            hunks,
        };
        return Ok(ApplyTarget::Patch(source, apply_args(&[], three_way)));
    }
    let model = model.ok_or_else(nothing)?;
    let DiffSource::Query {
        args,
        worktree: false,
    } = model.model.source()
    else {
        return Ok(ApplyTarget::InWorktree);
    };
    let how = apply_args(args, three_way);
    let in_model = |item: &Item| {
        let other = ModelItem::of(ed, b, item)?;
        Arc::ptr_eq(&other.model, &model.model).then_some(other.part)
    };
    let selected = match region {
        Some(r) => region_selection(ed, b, inv.view, r, in_model).ok_or_else(nothing)?,
        None => vec![match model.part {
            Part::Stat { file } | Part::File { file } => (file, Selection::File),
            Part::Hunk { file, part } => (file, Selection::Part(part)),
        }],
    };
    let patch = selected_patch(&model.model, &selected)?;
    Ok(ApplyTarget::Patch(PatchSource::Ready(patch), how))
}

/// Match changed rows by side, source line number and bytes. Git can split or join
/// the displayed hunks differently when asked for the entire file with context.
fn trace_patch(
    shown: &FileDiff,
    selected: &[(usize, RegionLines)],
    full: &DiffSet,
) -> Result<Bytes, PatchError> {
    if full.truncated {
        return Err(PatchError::Truncated);
    }
    let (file, diff) = full.file(&shown.path).ok_or(PatchError::NotEnoughContext)?;
    let mut wanted = FxHashSet::default();
    for (i, lines) in selected {
        let RegionLines::Body(range) = lines else {
            return Err(PatchError::NotEnoughContext);
        };
        let hunk = &shown.hunks[*i];
        for (i, (row, line)) in (0..).zip(numbered_lines(shown, hunk)) {
            if range.contains(&i) && matches!(row.kind, LineKind::Added | LineKind::Removed) {
                wanted.insert((row, line));
            }
        }
    }
    let mut hunks = Vec::new();
    for (i, hunk) in diff.hunks.iter().enumerate() {
        if wanted.is_empty() {
            break;
        }
        let lines: Vec<_> = numbered_lines(diff, hunk)
            .map(|line| wanted.remove(&line))
            .collect();
        if lines.contains(&true) {
            hunks.push((i, RegionLines::Changes(lines)));
        }
    }
    if !wanted.is_empty() {
        return Err(PatchError::NotEnoughContext);
    }
    PatchBuilder::new(full).regions(file, hunks.iter().map(|(i, lines)| (*i, lines)), false)
}

impl PatchSource {
    async fn load(self, core: &AsyncCx, inv: &Invocation, repo: &RepoHandle) -> Result<Bytes, CmdError> {
        let (oid, shown, file, hunks) = match self {
            Self::Ready(bytes) => return Ok(bytes),
            Self::Trace {
                oid,
                shown,
                file,
                hunks,
            } => (oid, shown, file, hunks),
        };
        let diff = &shown.files[file];
        let rev = Rev {
            rev: oid,
            files: diff.orig.iter().chain([&diff.path]).cloned().collect(),
        };
        let query = revision::query_for(&rev).with_flags(&[
            "--root",
            "--no-textconv",
            "--find-renames",
            "--full-index",
            "-U3",
        ]);
        crate::safety::checking(core, inv, async {
            let full = repo
                .read(DiffQuery::new(query.args.iter().cloned()), inv.cancel.clone())
                .await
                .map_err(sections::git_error)?;
            core.services()
                .cpu
                .run(Prio::Interactive, inv.cancel.clone(), move |_| {
                    trace_patch(&shown.files[file], &hunks, &full)
                })
                .await?
                .map_err(|err| CmdError::user(err.to_string()))
        })
        .await
    }
}

pub(super) async fn apply(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    apply_with(core, inv, false).await
}

pub(super) async fn apply_3way(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    apply_with(core, inv, true).await
}

async fn apply_with(core: AsyncCx, inv: Invocation, three_way: bool) -> CmdResult {
    let target = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(inv.buffer);
        sections::require_current_rows(ed, inv.buffer)?;
        apply_target(ed, &inv, three_way)
    })??;
    let (repo, patch, how, plan) = match target {
        ApplyTarget::InWorktree => return Err(CmdError::user(PatchError::AlreadyApplied.to_string())),
        ApplyTarget::Untracked => {
            menus::open(&core, &inv, "git.am").await?;
            if three_way {
                core.update(|cx| {
                    let mut args = menu::args(cx.editor());
                    args.push(Arc::from("--3way"));
                    crate::commit::give_args(cx, &args, None)
                })??;
            }
            return Ok(());
        }
        ApplyTarget::Staged => {
            let (repo, patch, plan) = crate::apply::staged_patch(&core, &inv, three_way).await?;
            (repo, patch, apply_args(&[], three_way), plan)
        }
        ApplyTarget::Patch(source, how) => {
            let repo = repository(&core, &inv).await?;
            let patch = source.load(&core, &inv, &repo).await?;
            let plan = Plan::new("check it and try again")
                .paths(&core, &repo, &named_files(&patch))
                .await?;
            (repo, patch, how, plan)
        }
    };
    // A 3-way merge may succeed even if a plain apply would fail.
    if how.conflicts == Conflicts::Fail {
        check(&repo, &patch, how).await?;
    }
    let op = WriteOp::apply(patch, how).map_err(|err| CmdError::user(err.to_string()))?;
    process_buffer::run(&core, &repo, GitRun::Write(op.only_if(plan.still(&repo))))
        .await
        .map(drop)
}

/// If the reverse patch applies, the work tree already has the change.
async fn check(repo: &RepoHandle, patch: &Bytes, how: ApplyArgs) -> CmdResult {
    let refused = |reverse: bool| async move {
        let mut argv = ApplyArgs { reverse, ..how }
            .argv()
            .map_err(|err| CmdError::user(err.to_string()))?;
        argv.insert(1, "--check".to_owned());
        let inv = GitInvocation::read(argv).input(Input::Bytes(patch.clone()));
        let out = repo
            .run(inv, CancelToken::detached())
            .await
            .map_err(|err| CmdError::user(err.to_string()))?;
        if out.truncated {
            return Err(CmdError::user("Git's patch check was cut short"));
        }
        Ok::<_, CmdError>((!out.success()).then(|| String::from_utf8_lossy(&out.stderr).into_owned()))
    };
    let Some(stderr) = refused(false).await? else {
        return Ok(());
    };
    let applied = refused(true).await?.is_none();
    Err(CmdError::user(refusal(&stderr, &named_files(patch), applied)))
}

pub(super) fn refusal(stderr: &str, files: &[impl std::fmt::Display], applied: bool) -> String {
    let errors: Vec<&str> = stderr
        .lines()
        .filter_map(|line| line.strip_prefix("error: "))
        .collect();
    // Git's generic refusal omits the line number that `patch failed` supplies.
    let failed = errors.iter().find_map(|e| {
        let (file, line) = e.strip_prefix("patch failed: ")?.rsplit_once(':')?;
        Some((file, line))
    });
    let file = failed
        .map(|(file, _)| file.to_owned())
        .or_else(|| {
            errors
                .iter()
                .find_map(|e| e.split_once(": ").map(|(file, _)| file.to_owned()))
        })
        .or_else(|| files.first().map(ToString::to_string));
    let change = file.map_or_else(|| "the change".to_owned(), |file| format!("the change to {file}"));
    if applied {
        return format!("git.apply: {change} is already in the working tree");
    }
    let why = match failed {
        Some((_, line)) => format!("the file no longer has the lines it changes (from line {line})"),
        None => errors
            .last()
            .map(|e| e.split_once(": ").map_or(*e, |(_, why)| why))
            .unwrap_or("git refused it")
            .to_owned(),
    };
    format!("git.apply: {change} does not apply to the working tree: {why}")
}

#[cfg(test)]
mod tests {
    use ned_git::diff_model::DiffModels;
    use ned_git::parse::diff;

    use super::*;

    #[test]
    fn selecting_one_file_does_not_hide_a_cut_diff() {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let models = DiffModels::new(rt.handle().clone());
        let mut diff = diff::parse(&Bytes::from_static(
            b"diff --git a a\n--- a\n+++ a\n@@ -1 +1 @@\n-a\n+b\n",
        ));
        diff.truncated = true;
        let model = models.of_set(
            std::path::Path::new("."),
            ned_base::Generation::default(),
            DiffSource::Staged,
            &diff,
        );
        assert!(selected_patch(&model, &[(0, Selection::File)]).is_err());
    }
}
