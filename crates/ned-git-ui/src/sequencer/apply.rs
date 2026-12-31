// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Without a commit, HEAD cannot tell us which changes belong to earlier
//! successful steps. Keep their index tree until Git removes the sequencer.

use std::collections::BTreeSet;
use std::io;

use ned_base::CancelToken;
use ned_core::files::save::FileEdit;
use ned_core::{AsyncCx, CmdError, CmdResult, Invocation};
use ned_git::ops::path_input;
use ned_git::parse::quoted_path::RepoPath;
use ned_git::parse::sequencer::{Sequence, SequenceCommit, parse_todo};
use ned_git::{RepoHandle, Scopes, WriteOp};
use ned_platform::fs::{Expect, SaveRequest, Vfs};

use super::{SEQUENCE, finish_picks, run_editing};
use crate::menus::{self, RepoConfig, read_git_bytes};
use crate::process_buffer::{self, GitRun};
use crate::revision::is_full_oid;
use crate::safety::{self, Discard, Head, IndexUse, Plan, checking, run_git_if};
use crate::stash_cleanup::changed_paths;

const SAVED: &str = "sequencer/ned-staged";

pub(crate) struct SavedStep {
    tree: String,
    head: Option<String>,
    pub staged: BTreeSet<RepoPath>,
}

/// An empty list of paths means the range started clean. A missing record
/// means the starting index is unknown, including for an external range.
pub(crate) async fn saved_step(
    vfs: &dyn Vfs,
    repo: &RepoHandle,
    sequence: &Sequence,
) -> Result<Option<SavedStep>, CmdError> {
    let Some(stopped) = sequence.todo.first().and_then(|line| line.oid.as_deref()) else {
        return Ok(None);
    };
    let file = repo.paths().git_dir.join(SAVED);
    let bytes = match vfs.read_max(&file, ned_git::cli::BULK_LIMIT as u64).await {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(CmdError::user(format!("Cannot read the starting index: {err}"))),
    };
    let invalid = || CmdError::user("Invalid saved sequencer index");
    let mut fields = bytes.split(|b| *b == 0);
    let mut oid = || {
        fields
            .next()
            .and_then(|s| std::str::from_utf8(s).ok())
            .ok_or_else(invalid)
    };
    let (commit, tree, head) = (oid()?, oid()?, oid()?);
    if !bytes.ends_with(&[0])
        || !is_full_oid(commit)
        || !is_full_oid(tree)
        || !(head.is_empty() || is_full_oid(head))
    {
        return Err(invalid());
    }
    // Another Git client may have advanced the same todo.
    if stopped.is_empty() || !commit.starts_with(stopped) {
        return Ok(None);
    }
    Ok(Some(SavedStep {
        tree: tree.to_owned(),
        head: (!head.is_empty()).then(|| head.to_owned()),
        staged: fields
            .filter(|p| !p.is_empty())
            .map(RepoPath::from_bytes)
            .collect(),
    }))
}

fn action(command: &str) -> &'static str {
    if command == "revert" { "revert" } else { "pick" }
}

/// Use Git's revision walk. A picked range runs oldest first, a reverted
/// range newest first, and an explicit list keeps the selected order.
async fn steps(repo: &RepoHandle, command: &str, revs: &[String]) -> Result<Vec<SequenceCommit>, CmdError> {
    let mut args = vec![
        "log",
        "--no-walk=unsorted",
        "--no-show-signature",
        SequenceCommit::FORMAT,
    ];
    if command == "cherry-pick" && matches!(revs, [rev] if rev.contains("..") || rev.contains("^-")) {
        args.push("--reverse");
    }
    for rev in revs {
        menus::check_rev(rev)?;
        args.push(if rev == "-" { "@{-1}" } else { rev.as_str() });
    }
    args.push("--");
    let commits = SequenceCommit::parse(&read_git_bytes(repo, &args).await?);
    if commits.is_empty() || commits.iter().any(|c| !is_full_oid(&c.oid)) {
        return Err(CmdError::user("Cannot determine the commits to apply"));
    }
    Ok(commits)
}

pub(super) async fn start(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    args: &[String],
    revs: &[String],
) -> CmdResult {
    let (commits, (plan, changes)) = checking(core, inv, async {
        let commits = steps(repo, &args[0], revs).await?;
        let ids: Vec<_> = commits.iter().map(|c| c.oid.clone()).collect();
        let plan = Plan::new("nothing was applied").replay(core, None, &ids, args[0] == "revert");
        Ok((commits, plan.index_changes(core, repo, IndexUse::Apply).await?))
    })
    .await?;
    let staged = safety::staged_paths(&changes);
    apply_picks(core, repo, args, &commits, plan, &changes.0, &staged).await
}

/// Git writes only the steps it was given. Append the remainder to the
/// stopped step so the status view and other Git clients see the same todo.
async fn save_stop(
    core: &AsyncCx,
    repo: &RepoHandle,
    command: &str,
    pending: &[SequenceCommit],
    tree: &str,
    head: &Head,
    staged: &[RepoPath],
) -> CmdResult {
    let step = &pending[0];
    let todo = repo.paths().git_dir.join("sequencer/todo");
    let action = action(command);
    let stopped = FileEdit::read(core, &todo)
        .await?
        .apply(core, |bytes| {
            if bytes.is_empty() {
                return Ok((None, false));
            }
            let lines = parse_todo(&String::from_utf8_lossy(bytes));
            let [line] = lines.as_slice() else {
                return Err(CmdError::user("The sequencer todo changed"));
            };
            let id = line.oid.as_deref().unwrap_or_default();
            if line.command() != action || id.is_empty() || !step.oid.starts_with(id) {
                return Err(CmdError::user("The sequencer todo changed"));
            }
            if pending.len() == 1 {
                return Ok((None, true));
            }
            let mut todo = bytes.to_vec();
            for next in &pending[1..] {
                todo.extend_from_slice(format!("{action} {} {}\n", next.oid, next.subject).as_bytes());
            }
            Ok((Some(todo.into()), true))
        })
        .await?;
    if !stopped {
        return Ok(());
    }
    crate::sections::rescan(repo, Scopes::SEQUENCE);
    let tip = head.commit.as_deref().unwrap_or_default();
    let mut record = format!("{}\0{tree}\0{tip}\0", step.oid).into_bytes();
    record.extend_from_slice(&path_input(staged.iter()));
    let request = SaveRequest {
        expect: Expect::Absent,
        no_follow: true,
        ..Default::default()
    };
    core.services()
        .vfs
        .save(&repo.paths().git_dir.join(SAVED), record.into(), &request)
        .await
        .map_err(|err| CmdError::user(format!("Cannot record the starting index: {err}")))?;
    Ok(())
}

async fn apply_picks(
    core: &AsyncCx,
    repo: &RepoHandle,
    args: &[String],
    commits: &[SequenceCommit],
    mut plan: Plan,
    head: &Head,
    staged: &[RepoPath],
) -> CmdResult {
    let command = &args[0];
    for (i, step) in commits.iter().enumerate() {
        let tree = crate::wip::index_tree(core, repo).await?;
        if !is_full_oid(&tree) {
            return Err(CmdError::user("Cannot determine the index tree"));
        }
        let mut argv = args.to_vec();
        // Force the sequencer even for a root commit, where ^! excludes no parents.
        // A plain single pick can stop without a todo or options.no-commit.
        argv.push("--do-walk".to_owned());
        argv.push(format!("{}^!", step.oid));
        if let Err(err) = run_editing(core, repo, &argv, plan.index_tree(&tree)).await {
            let err = err.error;
            save_stop(core, repo, command, &commits[i..], &tree, head, staged)
                .await
                .map_err(|e| CmdError::UserLiteral(format!("{err}. {e}").into()))?;
            return Err(err);
        }
        finish_picks(core, repo, command).await?;
        if let Some(next) = commits.get(i + 1) {
            plan = Plan::new("the next step was not applied")
                .head(head)
                .sequence(None)
                .replay(core, None, std::slice::from_ref(&next.oid), command == "revert");
        } else {
            break;
        }
    }
    Ok(())
}

fn replay_args(command: &str, options: &RepoConfig) -> Vec<String> {
    let mut args = vec![command.to_owned(), "--no-commit".to_owned()];
    for key in ["mainline", "strategy", "strategy-option"] {
        for value in options.all(&format!("options.{key}")) {
            args.push(format!("--{key}={value}"));
        }
    }
    if let Some(value) = options.get("options.allow-rerere-auto") {
        args.push(
            if menus::git_true(value) {
                "--rerere-autoupdate"
            } else {
                "--no-rerere-autoupdate"
            }
            .into(),
        );
    }
    args
}

/// Native --skip runs reset --merge HEAD, which would also undo every earlier
/// pick. Restore only the stopped step, leaving unrelated working edits alone.
async fn restore_step(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    sequence: &Sequence,
    step: &SavedStep,
) -> CmdResult {
    let paths = checking(core, inv, changed_paths(repo, &["--cached", &step.tree])).await?;
    let plan = Plan::new("nothing was skipped")
        .names("HEAD", step.head.as_deref())
        .replay(core, Some(&step.tree), &[], false)
        .discard_step(
            core,
            inv,
            repo,
            sequence.clone(),
            Discard::SkipApply { paths: &paths },
        )
        .await?;
    if !paths.is_empty() {
        let paths: Vec<_> = paths.into_iter().collect();
        let args = [
            "restore",
            "--staged",
            "--worktree",
            "--no-recurse-submodules",
            "--source",
            &step.tree,
        ];
        let op = WriteOp::on_paths(SEQUENCE, &args, &paths).only_if(plan.still(repo));
        process_buffer::run(core, repo, GitRun::Write(op)).await?;
    } else {
        plan.check(repo).await?;
    }
    Ok(())
}

/// Git's --continue can commit even a no-commit revert. End the step with
/// the index intact and apply the rest in todo order.
pub(super) async fn resume(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    command: &str,
    sequence: Sequence,
    options: RepoConfig,
    skip: Option<SavedStep>,
) -> CmdResult {
    if sequence.todo.iter().any(|line| line.command() != action(command)) {
        return Err(CmdError::user(format!("Unexpected command in {command} todo")));
    }
    let commits = checking(core, inv, remaining(repo, &sequence)).await?;
    let mut guard = Plan::new("the changes were left staged");
    if let Some(step) = &skip {
        restore_step(core, inv, repo, &sequence, step).await?;
        guard = guard.index_tree(&step.tree).names("HEAD", step.head.as_deref());
    }
    let (plan, changes) = checking(core, inv, guard.index_changes(core, repo, IndexUse::Apply)).await?;
    if !safety::unmerged_in_status(&changes).is_empty() {
        return Err(CmdError::user("Cannot continue due to unresolved conflicts"));
    }
    // Quit removes our record. Keep prior changes and any manual resolutions,
    // excluding earlier automatic picks.
    let mut staged = safety::staged_paths(&changes);
    if let Some(step) = skip {
        staged.retain(|p| step.staged.contains(p));
    } else if !commits.is_empty()
        && !staged.is_empty()
        && let Some(step) = saved_step(&*core.services().vfs, repo, &sequence).await?
        && let Some(auto) =
            safety::object_with_cancel(repo, "AUTO_MERGE^{tree}", &CancelToken::detached()).await?
    {
        let resolved = changed_paths(repo, &["--cached", &auto]).await?;
        staged.retain(|p| step.staged.contains(p) || resolved.contains(p));
    }
    let quit = plan.clone().resume(core, sequence)?;
    run_git_if(core, repo, SEQUENCE, &[command, "--quit"], quit).await?;
    if commits.is_empty() {
        return Ok(());
    }
    let ids: Vec<_> = commits.iter().map(|c| c.oid.clone()).collect();
    let plan = plan.sequence(None).replay(core, None, &ids, command == "revert");
    let args = replay_args(command, &options);
    apply_picks(core, repo, &args, &commits, plan, &changes.0, &staged).await
}

/// Resolve abbreviated names before quitting. A todo is an ordered list of
/// individual commits, so don't run another revision walk or collapse repeats.
async fn remaining(repo: &RepoHandle, sequence: &Sequence) -> Result<Vec<SequenceCommit>, CmdError> {
    let mut revs = Vec::new();
    for line in sequence.remaining() {
        let oid = line
            .oid
            .as_ref()
            .ok_or_else(|| CmdError::user("Missing commit in sequencer todo"))?;
        menus::check_rev(oid)?;
        revs.push(oid.clone());
    }
    let mut ids = Vec::new();
    for batch in ned_git::ops::path_batches(&revs) {
        ids.extend(super::commit_ids(repo, batch).await?);
    }
    Ok(sequence
        .remaining()
        .zip(ids)
        .map(|(line, oid)| SequenceCommit {
            abbrev: line.oid.clone().unwrap_or_default(),
            subject: line.rest.clone(),
            oid,
        })
        .collect())
}
