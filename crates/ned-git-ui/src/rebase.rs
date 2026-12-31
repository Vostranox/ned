// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Rebase commands and the interactive todo list. The sleeping editor releases the write lane
//! while the user edits unless Git holds `index.lock`.

use std::ffi::OsString;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{CancelToken, ErrorKind, Kinded};
use ned_core::command::StaticPlace;
use ned_core::command::args::{ArgSpec, ArgValue, Args, Initial};
use ned_core::compare::base::short_rev;
use ned_core::edit::{Caps, Origin};
use ned_core::files::encoding::FileForm;
use ned_core::list::index::Visit;
use ned_core::modal::state::SPECIAL;
use ned_core::mode::{Detect, ModeDef};
use ned_core::prompt::{Asker, ask};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::shell::ShellKind;
use ned_core::value::Callback;
use ned_core::view::pointer;
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Cx, Editor, Handler, Invocation};
use ned_git::RepoHandle;
use ned_git::cli::{Input, Invocation as GitInvocation};
use ned_git::parse::quoted_path::RepoPath;
use ned_git::parse::sequencer::{Sequence, SequenceKind, todo_line, todo_target};
use ned_git::repo::class::Classes;
use ned_git::{Editor as GitEditor, GitError, WriteOp};
use ned_text::{Selection, Text};
use tokio_util::bytes::Bytes;

use crate::AsyncRun;
use crate::SyncRun;
use crate::blame;
use crate::branch::{self, ref_names};
use crate::commit::{self, EditMode};
use crate::log;
use crate::menus::RefInput;
use crate::menus::{
    self, MenuContext, args_of, choose, choose_ref, confirm, read_git, read_text, repository,
};
use crate::process_buffer::{self, GitRun, RunError};
use crate::rebase_faces;
use crate::revision::{self, Rev};
use crate::safety::{self, Discard, Plan, chosen_commit, run_git_if};
use crate::sections;
use crate::suffixes::{active_region, region_lines};

const MENU: &str = "git.rebase";

const PENDING_UPSTREAM: &str = "ned-upstream";

pub const REBASE_MODE: &str = "git-rebase-plan";

/// The language of git's todo list.
const TODO_LANGUAGE: &str = "git-rebase";

pub(crate) const REBASE: Classes = Classes::INDEX
    .union(Classes::WORKTREE)
    .union(Classes::REFS)
    .union(Classes::SEQUENCER);

pub(crate) fn on_host(repo: &RepoHandle) -> bool {
    ned_git::remote::is_remote(&repo.paths().worktree)
}

/// A remote Git process can't run the local server's `ned-edit`.
pub(crate) fn editor_env(ed: &Editor, repo: &RepoHandle) -> Option<OsString> {
    if on_host(repo) {
        return None;
    }
    let server = ned_api::server::server(ed)?;
    let path = server.endpoint()?.edit.clone()?;
    // The shell that runs `GIT_EDITOR` (git's own `sh`, on Windows too) reads it as a command line.
    Some(OsString::from(ShellKind::Posix.quote(&path.to_string_lossy())))
}

pub(crate) async fn run_with_editor<S: AsRef<str>>(
    core: &AsyncCx,
    repo: &RepoHandle,
    classes: Classes,
    argv: &[S],
) -> CmdResult {
    let inv = GitInvocation::new(classes | Classes::EDITOR, argv.iter().map(AsRef::as_ref));
    let (op, wait) = WriteOp::with_editor(inv, "GIT_EDITOR", GitEditor::Sleeping);
    commit::run_edited(core, repo, op, wait, EditMode::Once)
        .await
        .map_err(|e| e.error)
}

/// The local sleeping editor can serve both the todo list and subsequent messages.
async fn run_todo<S: AsRef<str>>(
    core: &AsyncCx,
    repo: &RepoHandle,
    argv: &[S],
    plan: Plan,
    prepare: Option<&str>,
) -> Result<(), RunError> {
    let (editor, mode) = match core
        .read(|r| editor_env(r.editor(), repo))
        .map_err(CmdError::from)?
    {
        Some(helper) => (helper, EditMode::Once),
        None if on_host(repo) => (
            "printf '%s\\n' 'ned: this message needs ned-edit, which does not run on a remote host: \
             the rebase stops here' >&2; false"
                .into(),
            EditMode::Once,
        ),
        None => (GitEditor::Sleeping.git_editor(), EditMode::Sequence),
    };
    let inv = GitInvocation::new(REBASE | Classes::EDITOR, argv.iter().map(AsRef::as_ref))
        .env("GIT_EDITOR", Some(editor));
    let sequence = match prepare {
        Some(script) => {
            let edit = GitEditor::Sleeping.git_editor();
            GitEditor::Command(format!("{script} \"$@\" || exit 1; {}", edit.to_string_lossy()).into())
        }
        None => GitEditor::Sleeping,
    };
    let (op, wait) = WriteOp::with_editor(inv, "GIT_SEQUENCE_EDITOR", sequence);
    commit::run_edited(core, repo, op.only_if(plan.still(repo)), wait, mode).await
}

/// Without `ned-edit`, scripted rebases keep Git's messages.
pub(crate) async fn run_sequenced(
    core: &AsyncCx,
    repo: &RepoHandle,
    argv: &[String],
    sequence_editor: &str,
    plan: Plan,
) -> Result<(), RunError> {
    let editor = core
        .read(|r| editor_env(r.editor(), repo))
        .map_err(CmdError::from)?;
    let inv = GitInvocation::new(REBASE | Classes::EDITOR, argv.iter().map(String::as_str));
    run_with_editors(core, repo, inv, sequence_editor, editor, plan).await
}

pub(crate) async fn run_with_editors(
    core: &AsyncCx,
    repo: &RepoHandle,
    inv: GitInvocation,
    sequence_editor: &str,
    editor: Option<OsString>,
    plan: Plan,
) -> Result<(), RunError> {
    let inv = inv
        .env("GIT_SEQUENCE_EDITOR", Some(OsString::from(sequence_editor)))
        .env(
            "GIT_EDITOR",
            Some(editor.unwrap_or_else(|| OsString::from("true"))),
        );
    let op = WriteOp::raw(inv).only_if(plan.still(repo));
    process_buffer::run_with_cause(core, repo, GitRun::Write(op))
        .await
        .map(drop)
}

fn rebase_args(core: &AsyncCx, inv: &Invocation) -> Result<Vec<String>, CmdError> {
    args_of(core, inv, MENU)
}

pub(crate) async fn sequence_kind(repo: &RepoHandle) -> Result<Option<SequenceKind>, CmdError> {
    repo.sequence_kind().await.map_err(sections::git_error)
}

/// Check both the checkout and intermediate trees, including a file added and later removed.
pub(crate) async fn replay(
    core: &AsyncCx,
    repo: &RepoHandle,
    plan: Plan,
    from: &str,
    onto: &str,
) -> Result<Plan, CmdError> {
    let tip = plan.tip()?;
    let range = if from == "--root" {
        vec!["--do-walk".to_owned(), tip.to_owned()]
    } else {
        vec![format!("{from}..{tip}")]
    };
    let plan = plan.replay(core, (onto != "--root").then_some(onto), &range, false);
    // Before Git 2.52 autostash ignores stash.index. Keep the staged tree reachable there.
    if repo
        .cached_git_version()
        .is_none_or(|v| v < ned_git::cli::version::GitVersion::new(2, 52, 0))
    {
        let (plan, changes, _) = plan.all_changes(core, repo, Some(false)).await?;
        return safety::protect_partial(core, repo, plan, &changes, true).await;
    }
    Ok(plan)
}

async fn rebase(
    core: &AsyncCx,
    repo: &RepoHandle,
    args: Vec<String>,
    rest: &[&str],
    plan: Plan,
) -> Result<(), RunError> {
    let mut argv = vec!["rebase".to_owned()];
    argv.extend(args);
    argv.extend(rest.iter().map(|s| (*s).to_owned()));
    if review_plan(&argv) {
        return run_todo(core, repo, &argv, plan, None).await;
    }
    run_sequenced(core, repo, &argv, "true", plan).await
}

async fn onto_plan(
    core: &AsyncCx,
    repo: &RepoHandle,
    target: &str,
    plan: Plan,
) -> Result<(String, Plan), CmdError> {
    let oid = chosen_commit(repo, target).await?;
    let plan = replay(core, repo, plan.names(target, Some(&oid)), &oid, &oid).await?;
    Ok((oid, plan))
}

async fn onto(core: &AsyncCx, repo: &RepoHandle, args: Vec<String>, target: &str, plan: Plan) -> CmdResult {
    let (oid, plan) = onto_plan(core, repo, target, plan).await?;
    rebase(core, repo, args, &[&oid], plan).await.map_err(|e| e.error)
}

async fn rebase_target(
    core: &AsyncCx,
    inv: &Invocation,
) -> Result<(RepoHandle, Plan, Rc<MenuContext>), CmdError> {
    const REFUSED: &str = "nothing was rebased";
    let shown = core.read(|r| menus::pressed_context(r.editor(), inv))?;
    let repo = repository(core, inv).await?;
    let plan = Plan::rewrite(core, inv, &repo, REFUSED).await?;
    let mut ctx = MenuContext::default();
    menus::read_repository(&repo, &mut ctx, true).await?;
    // A missing tracking ref changes the displayed action even with unchanged config.
    if plan.branch() != ctx.branch.as_deref()
        || shown
            .as_deref()
            .is_some_and(|shown| crate::remote::targets_changed(shown, &ctx) || shown.refs != ctx.refs)
    {
        return Err(CmdError::user(
            "The rebase target changed meanwhile: nothing was rebased",
        ));
    }
    Ok((repo, plan, shown.unwrap_or_else(|| Rc::new(ctx))))
}

async fn onto_push_remote(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let args = rebase_args(&core, &inv)?;
    let (repo, plan, ctx) = rebase_target(&core, &inv).await?;
    let branch = plan
        .branch()
        .ok_or_else(|| CmdError::user("No branch is checked out"))?;
    let remote = ctx
        .push_remote()
        .filter(|r| ctx.config.is_remote(r))
        .ok_or_else(|| {
            CmdError::user(format!(
                "No push-remote is configured for {branch} (b C sets one)"
            ))
        })?;
    let target = format!("refs/remotes/{remote}/{branch}");
    onto(&core, &repo, args, &target, plan).await
}

async fn onto_upstream(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let args = rebase_args(&core, &inv)?;
    let (repo, plan, ctx) = rebase_target(&core, &inv).await?;
    let branch = plan
        .branch()
        .ok_or_else(|| CmdError::user("No branch is checked out"))?;
    let Some(target) = ctx.upstream_target() else {
        let target = branch::choose_upstream(&core, &inv, &repo, branch).await?;
        let before = tracking_settings(&ctx.config, branch);
        let original = plan.tip()?.to_owned();
        let branch = branch.to_owned();
        let (onto, plan) = onto_plan(&core, &repo, &target, plan).await?;
        let result = rebase(&core, &repo, args, &[&onto], plan).await;
        // A conflict exits with an error, while edit and break exit successfully.
        if let Err(err) = &result
            && !matches!(err.cause.as_deref(), Some(GitError::Failed { .. }))
        {
            return result.map_err(|e| e.error);
        }
        let Some(seq) = repo.sequence().await.map_err(sections::git_error)? else {
            result.map_err(|e| e.error)?;
            return install_upstream(&core, &repo, &branch, &target, before).await;
        };
        let head = format!("refs/heads/{branch}");
        if matches!(seq.kind, SequenceKind::Rebase { .. })
            && seq.head_name.as_ref() == Some(&head)
            && seq.onto.as_ref() == Some(&onto)
            && original_tip(&core, &repo, seq.kind).await? == original
        {
            // Git removes this directory on completion, quit or abort, even outside ned.
            let file = rebase_dir(&repo, seq.kind).join(PENDING_UPSTREAM);
            let record = format!("{head}\0{onto}\0{target}\0{before}");
            core.services()
                .vfs
                .write_exclusive(&file, record.into(), Some(0o600))
                .await
                .map_err(|e| CmdError::user(format!("Cannot save the upstream choice: {e}")))?;
        }
        return result.map_err(|e| e.error);
    };
    // Git applies fetch refspecs when resolving the upstream. Check the ref itself
    // even when the new and old targets happen to point at the same commit.
    let local = branch.to_owned();
    let expected = target.clone();
    let plan = plan.also(move |repo| {
        let (local, expected) = (local.clone(), expected.clone());
        Box::pin(async move {
            if branch::local_upstream(&repo, &local).await? != Some(expected) {
                return Err(CmdError::user("The rebase target changed meanwhile"));
            }
            Ok(())
        })
    });
    onto(&core, &repo, args, &target, plan).await
}

/// Keep repeated values and distinguish an empty setting from an absent one.
fn tracking_settings(config: &menus::RepoConfig, branch: &str) -> String {
    let mut entries = String::new();
    for key in ["remote", "merge"] {
        for value in config.all(&format!("branch.{branch}.{key}")) {
            entries.push_str(key);
            entries.push('\n');
            entries.push_str(value);
            entries.push('\0');
        }
    }
    entries
}

async fn install_upstream(
    core: &AsyncCx,
    repo: &RepoHandle,
    branch: &str,
    target: &str,
    before: String,
) -> CmdResult {
    let argv = branch::upstream_args(branch, target);
    let plan = Plan::new("the upstream was left alone")
        .on(Some(branch))
        .sequence(None);
    let branch = branch.to_owned();
    let plan = plan.also(move |repo| {
        let (branch, before) = (branch.clone(), before.clone());
        Box::pin(async move {
            if tracking_settings(&menus::read_config(&repo).await?, &branch) != before {
                return Err(CmdError::user("The rebase target changed meanwhile"));
            }
            Ok(())
        })
    });
    run_git_if(core, repo, Classes::CONFIG, &argv, plan)
        .await
        .map(drop)
}

async fn read_rev(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    prompt: &str,
) -> Result<String, CmdError> {
    let names = ref_names(repo).await?;
    choose_ref(core, inv, prompt, &names.all(), None, RefInput::Revision).await
}

async fn onto_elsewhere(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let args = rebase_args(&core, &inv)?;
    let plan = Plan::rewrite(&core, &inv, &repo, "nothing was rebased").await?;
    let prompt = format!("Rebase {} onto", plan.branch().unwrap_or("HEAD"));
    let target = read_rev(&core, &inv, &repo, &prompt).await?;
    onto(&core, &repo, args, &target, plan).await
}

pub(crate) async fn ancestor(repo: &RepoHandle, commit: &str, head: &str) -> Result<String, CmdError> {
    let oid = chosen_commit(repo, commit).await?;
    assert_ancestor(repo, &oid, head).await?;
    Ok(oid)
}

async fn from_commit(repo: &RepoHandle, oid: &str) -> Result<String, CmdError> {
    let parent = first_parent(repo, oid, oid).await?;
    Ok(parent.unwrap_or_else(|| "--root".to_owned()))
}

/// No todo line picks a merge. A fixup would miss its target and flattening could lose changes.
pub(crate) async fn refuse_merge(repo: &RepoHandle, oid: &str) -> CmdResult {
    let merge = read_git(repo, &["rev-list", "--no-walk", "--merges", oid, "--"]).await?;
    if merge.trim().is_empty() {
        return Ok(());
    }
    Err(CmdError::user(format!(
        "{} is a merge: the rebase after an instant fixup or squash would flatten it",
        short_rev(oid)
    )))
}

/// `None` means a root commit. An unreachable parent at a shallow boundary is an error.
pub(crate) async fn first_parent(
    repo: &RepoHandle,
    oid: &str,
    name: &str,
) -> Result<Option<String>, CmdError> {
    // The raw commit keeps its parents even at a shallow boundary.
    let raw = read_git(repo, &["cat-file", "commit", oid]).await?;
    let parent = raw
        .lines()
        .take_while(|line| !line.is_empty())
        .find_map(|line| line.strip_prefix("parent "));
    let Some(parent) = parent else {
        return Ok(None);
    };
    let reachable = read_git(repo, &["rev-parse", "--verify", &format!("{oid}^")]).await?;
    if reachable.trim() != parent {
        return Err(CmdError::user(format!("Cannot resolve the parent of {name}")));
    }
    Ok(Some(parent.to_owned()))
}

fn review_plan(args: &[String]) -> bool {
    args.iter().any(|a| a == "-i" || a == "--interactive")
}

fn interactive_args(args: Vec<String>) -> Vec<String> {
    let mut argv = vec!["rebase".to_owned(), "-i".to_owned()];
    argv.extend(args.into_iter().filter(|a| a != "-i" && a != "--interactive"));
    argv
}

/// Returns the chosen commit's id and its parent (or `--root`) after checking the planned tip and merges.
pub(crate) async fn interactive_range(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    plan: &Plan,
    commit: &str,
    args: &[String],
) -> Result<(String, String), CmdError> {
    let oid = ancestor(repo, commit, plan.tip()?).await?;
    let from = confirm_merges(core, inv, repo, plan.tip()?, &oid, args).await?;
    Ok((oid, from))
}

pub(crate) async fn assert_ancestor(repo: &RepoHandle, commit: &str, head: &str) -> CmdResult {
    let args = ["merge-base", "--is-ancestor", commit, head];
    if !menus::git_test(repo, &args, &CancelToken::detached()).await? {
        return Err(CmdError::user(format!("{commit} isn't an ancestor of HEAD")));
    }
    Ok(())
}

/// The range includes `commit`. Return its parent or `--root`.
pub(crate) async fn confirm_merges(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    head: &str,
    commit: &str,
    args: &[String],
) -> Result<String, CmdError> {
    let from = from_commit(repo, commit).await?;
    confirm_merges_after(core, inv, repo, head, &from, args).await?;
    Ok(from)
}

/// Without `--rebase-merges`, flattening can discard changes made in merge commits.
async fn confirm_merges_after(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    head: &str,
    from: &str,
    args: &[String],
) -> CmdResult {
    let range = match from {
        "--root" => head.to_owned(),
        parent => format!("{parent}..{head}"),
    };
    let merges = read_git(repo, &["rev-list", "--merges", "--max-count=1", &range, "--"]).await?;
    let keeps_merges = args.iter().any(|a| a.starts_with("--rebase-merges"));
    if !merges.trim().is_empty()
        && !keeps_merges
        && !confirm(core, inv, "Proceed despite merge in rebase range? ").await?
    {
        return Err(CmdError::user("Abort"));
    }
    Ok(())
}

async fn interactive(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    log::will_select(&core, &inv)?;
    let repo = repository(&core, &inv).await?;
    let args = rebase_args(&core, &inv)?;
    let plan = Plan::rewrite(&core, &inv, &repo, "nothing was rebased").await?;
    let commit = log::read_commit(&core, &inv, &repo, "Interactively rebase from (included)").await?;
    let (oid, from) = interactive_range(&core, &inv, &repo, &plan, &commit, &args).await?;
    let mut argv = interactive_args(args);
    let plan = replay(&core, &repo, plan.names(&commit, Some(&oid)), &from, &from).await?;
    argv.push(from);
    run_todo(&core, &repo, &argv, plan, None)
        .await
        .map_err(|e| e.error)
}

async fn subset(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let args = rebase_args(&core, &inv)?;
    let plan = Plan::rewrite(&core, &inv, &repo, "nothing was rebased").await?;
    let base = read_rev(&core, &inv, &repo, "Rebase subset onto").await?;
    let onto = chosen_commit(&repo, &base).await?;
    let start = log::read_commit(
        &core,
        &inv,
        &repo,
        &format!("Rebase subset onto {base} starting at"),
    )
    .await?;
    let oid = ancestor(&repo, &start, plan.tip()?).await?;
    let from = from_commit(&repo, &oid).await?;
    let plan = plan.names(&base, Some(&onto)).names(&start, Some(&oid));
    let plan = replay(&core, &repo, plan, &from, &onto).await?;
    rebase(&core, &repo, args, &["--onto", &onto, &from], plan)
        .await
        .map_err(|e| e.error)
}

async fn one_commit(core: AsyncCx, inv: Invocation, action: &str, prompt: &str) -> CmdResult {
    log::will_select(&core, &inv)?;
    let repo = repository(&core, &inv).await?;
    let args = rebase_args(&core, &inv)?;
    if action == "reword" && on_host(&repo) {
        return Err(CmdError::user(
            "Rewording a commit requires ned-edit, which does not run on a remote host",
        ));
    }
    let plan = Plan::rewrite(&core, &inv, &repo, "nothing was rebased").await?;
    let commit = log::read_commit(&core, &inv, &repo, prompt).await?;
    rebase_at(&core, &inv, &repo, &commit, action, args, plan).await
}

/// Git abbreviates ids. A preserved merge takes its message from the third field.
fn line_editor(commit: &str, action: &str) -> String {
    let merge = match action {
        "drop" => r#"print "drop " $3; next"#,
        "reword" => r#"if ($2 == "-C") sub(/-C /, "-c ")"#,
        _ => r#"print; print "break"; next"#,
    };
    let program = format!(
        "!d && ($1 == \"pick\" || $1 == \"p\") && length($2) >= 4 && index(c, $2) == 1 \
         {{ sub(/^[^ ]+/, \"{action}\"); d = 1 }} \
         !d && ($1 == \"merge\" || $1 == \"m\") && $2 ~ /^-[cC]$/ && length($3) >= 4 && index(c, $3) == 1 \
         {{ d = 1; {merge} }} {{ print }} \
         END {{ if (!d) {{ print \"ned: no todo line picks \" c > \"/dev/stderr\"; exit 1 }} }}"
    );
    todo_editor(commit, &program)
}

/// Move only the new commit. Subject matching could fold other pending fixups.
pub(crate) fn fold_editor(commit: &str, tip: &str, action: &str) -> String {
    todo_editor(
        commit,
        &format!(
            r#"($1 == "pick" || $1 == "p") && length($2) >= 4 {{
            if (index("{tip}", $2) == 1) {{ moved++; next }}
            if (index(c, $2) == 1) {{ print; print "{action} {tip}"; found++; next }}
        }} {{ print }} END {{ if (found != 1 || moved != 1) exit 1 }}"#
        ),
    )
}

fn todo_editor(commit: &str, program: &str) -> String {
    format!(
        "ned_todo() {{ awk -v c={commit} '{program}' \"$1\" > \"$1.ned\" && mv -f \"$1.ned\" \"$1\"; }}; ned_todo"
    )
}

async fn rebase_at(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    commit: &str,
    action: &str,
    args: Vec<String>,
    plan: Plan,
) -> CmdResult {
    let full = ancestor(repo, commit, plan.tip()?).await?;
    safety::confirm_rebase(core, inv, repo, &plan, &full, action).await?;
    let from = confirm_merges(core, inv, repo, plan.tip()?, &full, &args).await?;
    let review = review_plan(&args);
    let mut argv = interactive_args(args);
    let plan = replay(core, repo, plan.names(commit, Some(&full)), &from, &from).await?;
    argv.push(from);
    let script = line_editor(&full, action);
    if review {
        return run_todo(core, repo, &argv, plan, Some(&script))
            .await
            .map_err(|e| e.error);
    }
    if action == "reword" && core.read(|r| editor_env(r.editor(), repo).is_none())? {
        // Autosquash can request more messages after the reword.
        let inv = GitInvocation::new(REBASE | Classes::EDITOR, argv)
            .env("GIT_SEQUENCE_EDITOR", Some(script.into()));
        let (op, wait) = WriteOp::with_editor(inv, "GIT_EDITOR", GitEditor::Sleeping);
        return commit::run_edited(core, repo, op.only_if(plan.still(repo)), wait, EditMode::Sequence)
            .await
            .map_err(|e| e.error);
    }
    run_sequenced(core, repo, &argv, &script, plan)
        .await
        .map_err(|e| e.error)
}

/// Use the buffer contents so blame sees the same line numbers after unsaved edits.
/// `line` is one-based. Blame returns all zeros for an uncommitted line.
async fn line_commit(repo: &RepoHandle, path: &str, line: u32, contents: Bytes) -> Result<String, CmdError> {
    let range = format!("{line},{line}");
    let blame = GitInvocation::read([
        "blame",
        "--porcelain",
        "-L",
        &range,
        "--contents",
        "-",
        "--",
        path,
    ]);
    let out = repo
        .run(blame.input(Input::Bytes(contents)), CancelToken::detached())
        .await
        .and_then(|out| out.complete_stdout("blame"))
        .map_err(sections::git_error)?;
    String::from_utf8_lossy(&out)
        .split_whitespace()
        .next()
        .map(str::to_owned)
        .ok_or_else(|| CmdError::user("git blame named no commit"))
}

async fn edit_line_commit(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    type Place = (PathBuf, u32, Text, FileForm);
    let place = core.update(|cx| -> Option<Place> {
        let ed = cx.editor();
        ed.flush(inv.buffer);
        let buffer = ed.buffers.get(inv.buffer)?;
        let file = buffer.file.as_ref()?.path.clone();
        let text = buffer.text().clone();
        let line = text.line_of(ed.views.get(inv.view)?.sels.primary().head);
        Some((file, line + 1, text, buffer.form()))
    })?;
    let (file, line, text, form) = place.ok_or_else(|| CmdError::user("Buffer isn't visiting a file"))?;
    let dir = file.parent().map(Path::to_path_buf).unwrap_or_default();
    let repo = sections::repo(&core, &dir).await?;
    let relative = file
        .strip_prefix(&repo.paths().worktree)
        .map_err(|_| CmdError::user("The file is not in the repository"))?
        .to_string_lossy()
        .into_owned();
    let args = rebase_args(&core, &inv)?;
    let plan = Plan::rewrite(&core, &inv, &repo, "nothing was rebased").await?;
    let contents = blame::encoded(&core, text, form).await?;
    let commit = line_commit(&repo, &relative, line, contents).await?;
    if commit.chars().all(|c| c == '0') {
        return Err(CmdError::user("The line is not committed yet"));
    }
    rebase_at(&core, &inv, &repo, &commit, "edit", args, plan).await
}

async fn autosquash(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    // Without an upstream the start is picked in a log-select buffer: the keys typed from now wait for it.
    log::will_select(&core, &inv)?;
    let repo = repository(&core, &inv).await?;
    let args = rebase_args(&core, &inv)?;
    let plan = Plan::rewrite(&core, &inv, &repo, "nothing was rebased").await?;
    let upstream = async {
        let upstream = chosen_commit(&repo, "@{upstream}").await.ok()?;
        let base = read_git(&repo, &["merge-base", plan.tip().ok()?, &upstream])
            .await
            .ok()?;
        (!base.trim().is_empty()).then_some((upstream, base))
    };
    let (base, plan) = if let Some((upstream, base)) = log::wait_for_git(&inv, upstream).await? {
        log::wont_select(&core, &inv)?;
        (base.trim().to_owned(), plan.names("@{upstream}", Some(&upstream)))
    } else {
        let commit = log::read_commit(&core, &inv, &repo, "Autosquash from (included)").await?;
        let oid = ancestor(&repo, &commit, plan.tip()?).await?;
        (from_commit(&repo, &oid).await?, plan.names(&commit, Some(&oid)))
    };
    confirm_merges_after(&core, &inv, &repo, plan.tip()?, &base, &args).await?;
    let review = review_plan(&args);
    let mut argv: Vec<String> = ["rebase", "-i", "--autosquash", "--keep-empty"]
        .map(str::to_owned)
        .to_vec();
    for arg in args {
        if arg != "--interactive" && !argv.contains(&arg) {
            argv.push(arg);
        }
    }
    let plan = replay(&core, &repo, plan, &base, &base).await?;
    argv.push(base);
    if review {
        return run_todo(&core, &repo, &argv, plan, None)
            .await
            .map_err(|e| e.error);
    }
    run_sequenced(&core, &repo, &argv, "true", plan)
        .await
        .map_err(|e| e.error)
}

async fn pending_rebase(repo: &RepoHandle) -> Result<Sequence, CmdError> {
    match repo.sequence().await.map_err(sections::git_error)? {
        Some(sequence) if matches!(sequence.kind, SequenceKind::Rebase { .. }) => Ok(sequence),
        _ => Err(CmdError::user("No rebase in progress")),
    }
}

/// Only continue, skip or edit the rebase at the same step.
async fn rebasing(repo: &RepoHandle) -> Result<(Plan, Sequence), CmdError> {
    let sequence = pending_rebase(repo).await?;
    let plan = Plan::new("the rebase was left alone")
        .stopped(repo, "REBASE_HEAD")
        .await?;
    Ok((plan, sequence))
}

async fn resuming(core: &AsyncCx, repo: &RepoHandle) -> Result<(Plan, Sequence), CmdError> {
    let (mut plan, sequence) = rebasing(repo).await?;
    if matches!(sequence.kind, SequenceKind::Rebase { interactive: false }) {
        // The apply backend has numbered patches instead of a todo list.
        let tip = original_tip(core, repo, sequence.kind).await?;
        plan = plan.replay(core, None, &[format!("REBASE_HEAD..{tip}")], false);
    }
    Ok((plan, sequence))
}

async fn resume_rebase(core: AsyncCx, inv: Invocation, action: &str) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let (plan, sequence) = resuming(&core, &repo).await?;
    let file = rebase_dir(&repo, sequence.kind).join(PENDING_UPSTREAM);
    let vfs = &core.services().vfs;
    // Read before Git removes the state directory. Never take command arguments
    // from a state file belonging to another branch or another rebase.
    let record = vfs.read_max(&file, ned_git::cli::BULK_LIMIT as u64).await.ok();
    let tracking = record.as_deref().and_then(|bytes| {
        let mut fields = std::str::from_utf8(bytes).ok()?.splitn(4, '\0');
        let (head, onto, target, before) = (fields.next()?, fields.next()?, fields.next()?, fields.next()?);
        let branch = head.strip_prefix("refs/heads/")?;
        (head == sequence.head_name.as_deref()?
            && onto == sequence.onto.as_deref()?
            && (target.starts_with("refs/heads/") || target.starts_with("refs/remotes/")))
        .then_some((branch, target, before))
    });
    let plan = if action == "--skip" {
        plan.discard_step(&core, &inv, &repo, sequence, Discard::Skip)
            .await?
    } else {
        plan.resume(&core, sequence)?
    };
    let argv = ["rebase".to_owned(), action.to_owned()];
    let result = run_sequenced(&core, &repo, &argv, "true", plan).await;
    if let Some((branch, target, before)) = tracking {
        if let Err(err) = &result {
            if err
                .cause
                .as_deref()
                .is_some_and(|e| e.kind() == ErrorKind::Cancelled)
            {
                let _ = vfs.remove_file(&file).await;
            }
        } else if sequence_kind(&repo).await?.is_none() {
            return install_upstream(&core, &repo, branch, target, before.to_owned()).await;
        }
    }
    result.map_err(|e| e.error)
}

async fn rebase_edit(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let (plan, sequence) = rebasing(&repo).await?;
    run_todo(
        &core,
        &repo,
        &["rebase", "--edit-todo"],
        plan.sequence(Some(sequence.kind)),
        None,
    )
    .await
    .map_err(|e| e.error)
}

fn rebase_dir(repo: &RepoHandle, kind: SequenceKind) -> PathBuf {
    repo.paths().git_dir.join(match kind {
        SequenceKind::Rebase { interactive: true } => "rebase-merge",
        _ => "rebase-apply",
    })
}

async fn original_tip(core: &AsyncCx, repo: &RepoHandle, kind: SequenceKind) -> Result<String, CmdError> {
    // ORIG_HEAD can be replaced by a reset while resolving the conflict.
    let vfs = &core.services().vfs;
    let path = rebase_dir(repo, kind).join("orig-head");
    let original = vfs
        .read_max(&path, 128)
        .await
        .map_err(|e| CmdError::user(e.to_string()))?;
    let original = String::from_utf8_lossy(&original);
    if !crate::revision::is_full_oid(original.trim()) {
        return Err(CmdError::user("Cannot determine the original rebase tip"));
    }
    Ok(original.trim().to_owned())
}

async fn rebase_abort(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let sequence = pending_rebase(&repo).await?;
    let original = original_tip(&core, &repo, sequence.kind).await?;
    let plan = Plan::new("nothing was aborted")
        .stopped(&repo, "REBASE_HEAD")
        .await?
        .replay(&core, Some(&original), &[], false)
        .discard_step(
            &core,
            &inv,
            &repo,
            sequence,
            Discard::AbortRebase { original: &original },
        )
        .await?;
    run_git_if(&core, &repo, REBASE, &["rebase", "--abort"], plan)
        .await
        .map(drop)
}

/// Git uses the configured prefix on the help lines, even when subjects still start with `#`.
pub(super) fn comment_prefix(text: &Text) -> String {
    for n in (0..text.line_count()).rev() {
        let line = text.slice(text.line_range(n)).to_cow();
        if let Some((prefix, _)) = line.split_once(" p, pick ")
            && !prefix.is_empty()
            && !prefix.contains(char::is_whitespace)
        {
            return prefix.to_owned();
        }
    }
    "#".to_owned()
}

fn rewrite_action(line: &str, prefix: &str, action: Option<&str>) -> Option<String> {
    let commented = line.strip_prefix(prefix).map(str::trim_start);
    let body = commented.unwrap_or(line);
    let todo = todo_line(body)?;
    let Some(action) = action else {
        return Some(commented.map_or_else(|| format!("{prefix} {line}"), str::to_owned));
    };
    // A merge uses its commit as the source of the message.
    if todo.oid.is_none() || todo.command() == "merge" {
        return None;
    }
    let rest = body.split_once([' ', '\t'])?.1.trim_start();
    let rest = rest
        .strip_prefix("-C ")
        .or_else(|| rest.strip_prefix("-c "))
        .unwrap_or(rest);
    Some(format!("{action} {rest}"))
}

fn line_at_point(ed: &mut Editor, inv: &Invocation) -> Option<(u32, String)> {
    ed.flush(inv.buffer);
    let view = ed.views.get(inv.view)?;
    let text = ed.buffers.get(inv.buffer)?.text();
    let line = text.line_of(view.sels.primary().head);
    Some((line, text.slice(text.line_range(line)).to_cow().into_owned()))
}

/// An edit of the todo list, which is read-only to everything but its mode's commands.
fn edit_todo<'a>(
    cx: &'a mut Cx<'_>,
    b: ned_base::BufferId,
) -> Result<ned_core::edit::TxRef<'a>, ned_core::edit::EditError> {
    cx.edit_with(b, Origin::User, Caps::WRITABLE)
}

fn rewrite_line(cx: &mut Cx<'_>, inv: &Invocation, line: u32, with: &str, then: u32) -> CmdResult {
    let b = inv.buffer;
    let range = cx
        .editor()
        .buffers
        .get(b)
        .map(|buffer| buffer.text().line_range(line))
        .ok_or_else(|| CmdError::user("No buffer"))?;
    edit_todo(cx, b)
        .and_then(|mut tx| tx.replace(range, with))
        .map_err(|err| CmdError::user(err.to_string()))?;
    goto_line(cx, inv, then)
}

fn goto_line(cx: &mut Cx<'_>, inv: &Invocation, line: u32) -> CmdResult {
    let ed = cx.editor();
    // The edits map into the selections first: flushed later, they would move the point set here.
    ed.flush(inv.buffer);
    let at = ed
        .buffers
        .get(inv.buffer)
        .map(|b| b.text().line_range(line).start)
        .ok_or_else(|| CmdError::user("No buffer"))?;
    let view = ed
        .views
        .get_mut(inv.view)
        .ok_or_else(|| CmdError::user("No window"))?;
    let primary = view.sels.primary_index();
    view.sels.set(primary, Selection::at(at));
    Ok(())
}

/// The boolean distinguishes an active region from point's line.
fn lines_at(ed: &Editor, inv: &Invocation) -> Option<(Range<u32>, bool)> {
    let text = ed.buffers.get(inv.buffer)?.text();
    if let Some((_, region)) = active_region(ed, inv) {
        let (first, last) = region_lines(text, &region);
        return Some((first..last + 1, true));
    }
    let line = text.line_of(ed.views.get(inv.view)?.sels.primary().head);
    Some((line..line + 1, false))
}

type Edits = Vec<(Range<usize>, String)>;

fn rewrite_actions(cx: &mut Cx<'_>, inv: &Invocation, action: Option<&str>) -> CmdResult {
    cx.editor().flush(inv.buffer);
    let (lines, region) = lines_at(cx.editor(), inv).ok_or_else(|| CmdError::user("No line"))?;
    let text = cx
        .editor()
        .buffers
        .get(inv.buffer)
        .map(|b| b.text().clone())
        .ok_or_else(|| CmdError::user("No buffer"))?;
    let prefix = comment_prefix(&text);
    let edits: Edits = lines
        .clone()
        .filter_map(|line| {
            let range = text.line_range(line);
            let with = rewrite_action(&text.slice(range.clone()).to_cow(), &prefix, action)?;
            Some((range, with))
        })
        .collect();
    if edits.is_empty() {
        return Err(CmdError::user(if region {
            "No commit line in the region"
        } else {
            "Not on a commit line"
        }));
    }
    apply_edits(cx, inv, edits, lines.end)
}

fn apply_edits(cx: &mut Cx<'_>, inv: &Invocation, edits: Edits, then: u32) -> CmdResult {
    {
        let mut tx = edit_todo(cx, inv.buffer).map_err(|err| CmdError::user(err.to_string()))?;
        for (range, with) in edits.into_iter().rev() {
            tx.replace(range, &with)
                .map_err(|err| CmdError::user(err.to_string()))?;
        }
    }
    goto_line(cx, inv, then)
}

fn set_action(cx: &mut Cx<'_>, inv: &Invocation, action: &str) -> CmdResult {
    rewrite_actions(cx, inv, Some(action))
}

fn kill_line(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    rewrite_actions(cx, inv, None)
}

fn insert_below(cx: &mut Cx<'_>, inv: &Invocation, line: &str) -> CmdResult {
    let (at, _) = line_at_point(cx.editor(), inv).ok_or_else(|| CmdError::user("No line"))?;
    let end = cx
        .editor()
        .buffers
        .get(inv.buffer)
        .map(|b| b.text().line_range(at).end)
        .ok_or_else(|| CmdError::user("No buffer"))?;
    edit_todo(cx, inv.buffer)
        .and_then(|mut tx| tx.replace(end..end, &format!("\n{line}")))
        .map_err(|err| CmdError::user(err.to_string()))?;
    goto_line(cx, inv, at + 1)
}

fn break_line(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    insert_below(cx, inv, "break")
}

async fn exec_line(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let spec = ArgSpec::Text {
        prompt: Arc::from("Execute: "),
        history: Some(Arc::from("git-rebase-exec")),
        initial: Initial::Empty,
    };
    let ArgValue::Text(command) = ask(&core, Asker::of(&inv), &spec, None).await? else {
        return Ok(());
    };
    if command.trim().is_empty() {
        return Ok(());
    }
    core.update(|cx| insert_below(cx, &inv, &format!("exec {command}")))?
}

/// Each name stays bound until its own next definition. A rename must neither capture
/// a use of the new name nor let a later definition capture a rewritten operand.
fn label_uses(text: &Text, after: u32, label: &str, new: &str) -> Option<Edits> {
    let mut uses = Vec::new();
    if label == new {
        return Some(uses);
    }
    let (mut old_bound, mut new_bound) = (true, true);
    let prefix = comment_prefix(text);
    for n in after..text.line_count() {
        let range = text.line_range(n);
        let line = text.slice(range.clone()).to_cow();
        let commented = line.strip_prefix(&prefix);
        let body = commented.unwrap_or(&line).trim_start();
        let Some(todo) = todo_line(body) else { continue };
        match todo.command() {
            "label" if commented.is_none() => {
                old_bound &= todo.rest.trim_end() != label;
                new_bound &= todo.rest.trim_end() != new;
                if !old_bound && !new_bound {
                    break;
                }
            }
            "merge" | "reset" => {
                let mut start = range.end - todo.rest.len();
                for word in todo.rest.split([' ', '\t']).take_while(|w| !w.starts_with('#')) {
                    if new_bound && word == new {
                        return None;
                    }
                    if old_bound && word == label {
                        if !new_bound {
                            return None;
                        }
                        uses.push((start..start + word.len(), new.to_owned()));
                    }
                    start += word.len() + 1;
                }
            }
            _ => {}
        }
    }
    Some(uses)
}

fn labels(ed: &Editor, inv: &Invocation) -> Vec<String> {
    let Some(buffer) = ed.buffers.get(inv.buffer) else {
        return Vec::new();
    };
    let text = buffer.text();
    (0..text.line_count())
        .filter_map(|line| {
            let line = text.slice(text.line_range(line)).to_cow().into_owned();
            let (word, rest) = line.split_once(' ')?;
            matches!(word, "label" | "l").then(|| rest.trim().to_owned())
        })
        .collect()
}

async fn noncommit_action(
    core: AsyncCx,
    inv: Invocation,
    action: &str,
    prompt: &str,
    labelled: bool,
) -> CmdResult {
    let (line, current, offered) = core
        .update(|cx| {
            let ed = cx.editor();
            let (line, text) = line_at_point(ed, &inv)?;
            let offered = if labelled { labels(ed, &inv) } else { Vec::new() };
            Some((line, text, offered))
        })?
        .ok_or_else(|| CmdError::user("No line"))?;
    let operand = rebase_faces::target(&current)
        .filter(|_| todo_line(&current).is_some_and(|todo| todo.command() == action));
    let initial = operand.clone().map(|range| &current[range]);
    let target = if labelled {
        choose(&core, &inv, prompt, &offered, initial, false).await?
    } else {
        read_text(&core, &inv, &format!("{prompt}: "), initial.unwrap_or(""), None).await?
    };
    let name = target.trim();
    let target = if action == "update-ref" && !name.starts_with("refs/") {
        if !ned_git::worktree::valid_branch_name(name) {
            return Ok(());
        }
        // A qualified ref can create a branch. Only expand a short name that already exists.
        let repo = todo_repo(&core, &inv).await?;
        let full = format!("refs/heads/{name}");
        let probe = GitInvocation::read(["show-ref", "--verify", "--quiet", &full]);
        let out = repo
            .run(probe, inv.cancel.clone())
            .await
            .map_err(sections::git_error)?;
        if out.code() == Some(1) && out.stderr.is_empty() {
            return Ok(());
        }
        out.checked("show-ref").map_err(sections::git_error)?;
        full
    } else {
        target
    };
    let Some(target) = todo_target(action, &target) else {
        return Ok(());
    };
    core.update(|cx| {
        let Some(operand) = operand else {
            return insert_below(cx, &inv, &format!("{action} {target}"));
        };
        let ed = cx.editor();
        ed.flush(inv.buffer);
        let text = ed.buffers.get(inv.buffer).ok_or(CmdError::Cancelled)?.text();
        let at = text.line_range(line);
        if text.slice(at.clone()).to_cow() != current.as_str() {
            return Err(CmdError::Cancelled);
        }
        let range = at.start + operand.start..at.start + operand.end;
        let mut edits = vec![(range, target.to_owned())];
        if action == "label" {
            edits.extend(label_uses(text, line + 1, &current[operand], target).ok_or(CmdError::Cancelled)?);
        }
        apply_edits(cx, &inv, edits, line + 1)
    })?
}

fn noop_line(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let (line, text) = line_at_point(cx.editor(), inv).ok_or_else(|| CmdError::user("No line"))?;
    let buffer = cx.editor().buffers.get(inv.buffer).ok_or(CmdError::Cancelled)?;
    let prefix = comment_prefix(buffer.text());
    let uncommented = text.strip_prefix(&prefix).map(str::trim);
    match text.trim() {
        "noop" => Ok(()),
        _ if uncommented == Some("noop") => rewrite_line(cx, inv, line, "noop", line + 1),
        _ => insert_below(cx, inv, "noop"),
    }
}

/// `merge -c` edits the message, `merge -C` reuses it.
fn merge_toggle_editmsg(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let (line, text) = line_at_point(cx.editor(), inv).ok_or_else(|| CmdError::user("No line"))?;
    if todo_line(&text).is_none_or(|todo| todo.command() != "merge") {
        return Err(CmdError::user("Not on a merge line"));
    }
    let flag = rebase_faces::merge_flag(&text)
        .ok_or_else(|| CmdError::user("The merge names no commit to take its message from"))?;
    let mut toggled = text;
    let editing = &toggled[flag.clone()] == "-c";
    toggled.replace_range(flag, if editing { "-C" } else { "-c" });
    rewrite_line(cx, inv, line, &toggled, line)
}

async fn insert_commit(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = todo_repo(&core, &inv).await?;
    let names = ref_names(&repo).await?;
    let rev = choose_ref(
        &core,
        &inv,
        "Insert commit",
        &names.all(),
        None,
        RefInput::Revision,
    )
    .await?;
    let line = read_git(&repo, &["log", "-1", "--format=pick %h %s", &rev, "--"]).await?;
    if line.trim().is_empty() {
        return Ok(());
    }
    core.update(|cx| insert_below(cx, &inv, line.trim()))?
}

async fn todo_repo(core: &AsyncCx, inv: &Invocation) -> Result<RepoHandle, CmdError> {
    let file = core
        .read(|r| {
            r.editor()
                .buffers
                .get(inv.buffer)?
                .file
                .as_ref()
                .map(|f| f.path.clone())
        })?
        .ok_or_else(|| CmdError::user("Not a todo list of a repository"))?;
    let git_dir = git_dir_of(&file);
    if let Some(git_dir) = git_dir
        && let Some(repo) = core.update(|cx| sections::open_with_git_dir(cx, git_dir))?
    {
        return Ok(repo);
    }
    let dir = git_dir
        .and_then(worktree_of)
        .ok_or_else(|| CmdError::user("Not a todo list of a repository"))?;
    sections::repo(core, &dir).await
}

fn move_line(cx: &mut Cx<'_>, inv: &Invocation, up: bool) -> CmdResult {
    let (line, text) = line_at_point(cx.editor(), inv).ok_or_else(|| CmdError::user("No line"))?;
    let other = if up { line.checked_sub(1) } else { Some(line + 1) }
        .ok_or_else(|| CmdError::user("No line above"))?;
    let buffer_text = cx
        .editor()
        .buffers
        .get(inv.buffer)
        .map(|b| b.text().clone())
        .ok_or_else(|| CmdError::user("No buffer"))?;
    if other >= buffer_text.line_count() {
        return Err(CmdError::user("No line below"));
    }
    let neighbour = buffer_text
        .slice(buffer_text.line_range(other))
        .to_cow()
        .into_owned();
    let prefix = comment_prefix(&buffer_text);
    if todo_line(neighbour.strip_prefix(&prefix).unwrap_or(&neighbour).trim_start()).is_none() {
        return Err(CmdError::user("Only action lines move"));
    }
    let (first, second) = if up { (other, line) } else { (line, other) };
    let span = buffer_text.line_range(first).start..buffer_text.line_range(second).end;
    let swapped = if up {
        format!("{text}\n{neighbour}")
    } else {
        format!("{neighbour}\n{text}")
    };
    edit_todo(cx, inv.buffer)
        .and_then(|mut tx| tx.replace(span, &swapped))
        .map_err(|err| CmdError::user(err.to_string()))?;
    goto_line(cx, inv, other)
}

/// Git puts the list at `rebase-merge/git-rebase-todo` under the Git directory.
fn git_dir_of(file: &Path) -> Option<&Path> {
    file.parent()?.parent()
}

/// Linked worktrees and submodules keep their Git directories elsewhere.
fn worktree_of(git_dir: &Path) -> Option<PathBuf> {
    (git_dir.file_name()? == ".git")
        .then(|| git_dir.parent().map(Path::to_path_buf))
        .flatten()
}

pub(crate) fn todo_commit_at(
    ed: &Editor,
    buffer: &ned_core::buffer::Buffer,
    pos: ned_base::Pos,
) -> Option<Arc<str>> {
    if Some(buffer.major) != ned_core::mode::named(ed, REBASE_MODE) {
        return None;
    }
    let text = buffer.text();
    let line = text.slice(text.line_range(text.line_of(pos))).to_cow();
    let prefix = comment_prefix(text);
    let commit = todo_line(line.strip_prefix(&prefix).unwrap_or(&line).trim_start())?.oid?;
    // Git would interpret a leading dash in an untrusted todo list as an option.
    (!commit.is_empty() && !commit.starts_with('-')).then(|| Arc::from(commit))
}

/// `None` selects the revision window. `Some` previews without moving focus or scrolls an
/// existing prefix match forward (`true`) or backward (`false`).
async fn show_commit(core: AsyncCx, inv: Invocation, scroll: Option<bool>) -> CmdResult {
    let commit = core
        .update(|cx| crate::point::AtPoint::in_view(cx.editor(), inv.buffer, inv.view).commit)?
        .ok_or_else(|| CmdError::user("Not on a commit line"))?;
    if let Some(down) = scroll {
        let scrolled = core.update(|cx| {
            let ed = cx.editor();
            let shown = ed
                .views
                .iter()
                .filter(|(id, _)| *id != inv.view)
                .find(|(_, v)| {
                    revision::shown_rev(ed, v.buffer).is_some_and(|rev| {
                        rev.rev.starts_with(commit.as_ref()) || commit.starts_with(&*rev.rev)
                    })
                })
                .map(|(id, v)| (id, i64::from(v.layout.rows().saturating_sub(2).max(1))));
            if let Some((view, rows)) = shown {
                pointer::scroll(ed, view, if down { rows } else { -rows });
            }
            shown.is_some()
        })?;
        if scrolled {
            return Ok(());
        }
    }
    let repo = todo_repo(&core, &inv).await?;
    let rev = Rev {
        rev: commit,
        files: Arc::from([] as [RepoPath; 0]),
    };
    let how = if scroll.is_some() {
        Visit::Preview
    } else {
        Visit::Other
    };
    core.update(|cx| revision::open_revision(cx, &repo, rev, how).map(drop))?
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let ed = reg.editor();
    let plain = ned_core::mode::named(ed, "plain")
        .ok_or_else(|| RegisterError::Invalid(Arc::from("the plain mode is not defined")))?;
    let parent = ned_core::mode::named(ed, "page").unwrap_or(plain);
    let special = ed.reg.states.id(SPECIAL);
    let language = ned_core::syntax::languages::languages(ed).by_name(TODO_LANGUAGE);
    let owner = reg.unit();
    rebase_faces::install(reg)?;
    reg.mode(ModeDef {
        lighter: Some(Arc::from("Rebase")),
        language,
        initial_state: special,
        detect: Detect {
            files: vec![Arc::from("git-rebase-todo")],
            ..Detect::default()
        },
        setup: Some(Callback::Rust(Rc::new(rebase_faces::fontify_buffer))),
        ..sections::mode_def(REBASE_MODE, parent, owner, "An interactive rebase's todo list.")
    })?;
    let commands: [(&str, StaticPlace, &str, AsyncRun); 24] = [
        (
            "git.edit_line_commit",
            StaticPlace::Anywhere,
            "Rebase to stop at the commit that added the line at point.",
            |c, i, a| Box::pin(edit_line_commit(c, i, a)),
        ),
        (
            MENU,
            StaticPlace::Anywhere,
            "Show the rebase menu: rebase onto a branch, interactively or one commit; continue, skip or abort.",
            |c, i, _| Box::pin(async move { menus::open(&c, &i, MENU).await }),
        ),
        (
            "git.rebase_onto_pushremote",
            StaticPlace::Anywhere,
            "Rebase the current branch onto its push target.",
            |c, i, a| Box::pin(onto_push_remote(c, i, a)),
        ),
        (
            "git.rebase_onto_upstream",
            StaticPlace::Anywhere,
            "Rebase the current branch onto its upstream.",
            |c, i, a| Box::pin(onto_upstream(c, i, a)),
        ),
        (
            "git.rebase_branch",
            StaticPlace::Anywhere,
            "Rebase the current branch onto a branch or commit. The revision defaults to the ref or commit at point.",
            |c, i, a| Box::pin(onto_elsewhere(c, i, a)),
        ),
        (
            "git.rebase_interactive",
            StaticPlace::Anywhere,
            "Rebase interactively from a commit, its todo list edited. The revision defaults to the ref or \
             commit at point.",
            |c, i, a| Box::pin(interactive(c, i, a)),
        ),
        (
            "git.rebase_subset",
            StaticPlace::Anywhere,
            "Rebase the commits from a start onto a new base. Git normally flattens merges and drops changes \
             made only in merge commits. Use Rebase merges to recreate the merges.",
            |c, i, a| Box::pin(subset(c, i, a)),
        ),
        (
            "git.rebase_edit_commit",
            StaticPlace::Anywhere,
            "Rebase to stop at a commit and edit it. The revision defaults to the ref or commit at point.",
            |c, i, _| Box::pin(one_commit(c, i, "edit", "Edit commit")),
        ),
        (
            "git.rebase_reword_commit",
            StaticPlace::Anywhere,
            "Rebase to reword a commit's message. The revision defaults to the ref or commit at point.",
            |c, i, _| Box::pin(one_commit(c, i, "reword", "Reword commit")),
        ),
        (
            "git.rebase_remove_commit",
            StaticPlace::Anywhere,
            "Rebase to remove a commit. The revision defaults to the ref or commit at point.",
            |c, i, _| Box::pin(one_commit(c, i, "drop", "Remove commit")),
        ),
        (
            "git.rebase_autosquash",
            StaticPlace::Anywhere,
            "Combine squash and fixup commits with their targets. The revision defaults to the ref or commit at point.",
            |c, i, a| Box::pin(autosquash(c, i, a)),
        ),
        (
            "git.rebase_continue",
            StaticPlace::Anywhere,
            "Go on with the rebase in progress.",
            |c, i, _| Box::pin(resume_rebase(c, i, "--continue")),
        ),
        (
            "git.rebase_skip",
            StaticPlace::Anywhere,
            "Skip the commit the rebase stopped at.",
            |c, i, _| Box::pin(resume_rebase(c, i, "--skip")),
        ),
        (
            "git.rebase_edit",
            StaticPlace::Anywhere,
            "Edit the todo list of the rebase in progress.",
            |c, i, a| Box::pin(rebase_edit(c, i, a)),
        ),
        (
            "git.rebase_abort",
            StaticPlace::Anywhere,
            "Abort the rebase in progress.",
            |c, i, a| Box::pin(rebase_abort(c, i, a)),
        ),
        (
            "git.rebase_exec",
            StaticPlace::Modes(&["git-rebase-plan"]),
            "In a rebase todo list (`git.rebase_interactive`): add an exec line below point in the todo list.",
            |c, i, a| Box::pin(exec_line(c, i, a)),
        ),
        (
            "git.rebase_show_commit",
            StaticPlace::Modes(&["git-rebase-plan"]),
            "In a rebase todo list (`git.rebase_interactive`): show the commit of the todo line at point.",
            |c, i, _| Box::pin(show_commit(c, i, None)),
        ),
        (
            "git.rebase_show_or_scroll_up",
            StaticPlace::Modes(&["git-rebase-plan"]),
            "In a rebase todo list (`git.rebase_interactive`): show the commit of the todo line at point, or \
             scroll its window up.",
            |c, i, _| Box::pin(show_commit(c, i, Some(true))),
        ),
        (
            "git.rebase_show_or_scroll_down",
            StaticPlace::Modes(&["git-rebase-plan"]),
            "In a rebase todo list (`git.rebase_interactive`): show the commit of the todo line at point, or \
             scroll its window down.",
            |c, i, _| Box::pin(show_commit(c, i, Some(false))),
        ),
        (
            "git.rebase_insert",
            StaticPlace::Modes(&["git-rebase-plan"]),
            "In a rebase todo list (`git.rebase_interactive`): insert a pick line below point. \
             The commit defaults to the one on the current line.",
            |c, i, a| Box::pin(insert_commit(c, i, a)),
        ),
        (
            "git.rebase_label",
            StaticPlace::Modes(&["git-rebase-plan"]),
            "In a rebase todo list (`git.rebase_interactive`): add a label line below point, or rename the \
             label at point.",
            |c, i, _| Box::pin(noncommit_action(c, i, "label", "Label (ref name)", false)),
        ),
        (
            "git.rebase_reset",
            StaticPlace::Modes(&["git-rebase-plan"]),
            "In a rebase todo list (`git.rebase_interactive`): add a reset line below point, or change the \
             one at point.",
            |c, i, _| Box::pin(noncommit_action(c, i, "reset", "Reset to label", true)),
        ),
        (
            "git.rebase_update_ref",
            StaticPlace::Modes(&["git-rebase-plan"]),
            "In a rebase todo list (`git.rebase_interactive`): add an update-ref line below point, or change \
             the one at point.",
            |c, i, _| Box::pin(noncommit_action(c, i, "update-ref", "Update full ref", false)),
        ),
        (
            "git.rebase_merge",
            StaticPlace::Modes(&["git-rebase-plan"]),
            "In a rebase todo list (`git.rebase_interactive`): add a merge line below point, or change the \
             label of the one at point.",
            |c, i, _| Box::pin(noncommit_action(c, i, "merge", "Merge label", true)),
        ),
    ];
    for (name, place, doc, run) in commands {
        reg.command(CommandDef::at(place, name, doc, Handler::Async(run)))?;
    }
    let actions: [(&str, &str, SyncRun); 14] = [
        (
            "git.rebase_pick",
            "In a rebase todo list (`git.rebase_interactive`): use the commit at point.",
            |cx, i, _| set_action(cx, i, "pick"),
        ),
        (
            "git.rebase_reword",
            "In a rebase todo list (`git.rebase_interactive`): use the commit at point, editing its message.",
            |cx, i, _| set_action(cx, i, "reword"),
        ),
        (
            "git.rebase_edit_line",
            "In a rebase todo list (`git.rebase_interactive`): stop at the commit at point to amend it.",
            |cx, i, _| set_action(cx, i, "edit"),
        ),
        (
            "git.rebase_squash",
            "In a rebase todo list (`git.rebase_interactive`): meld the commit at point into the previous \
             one.",
            |cx, i, _| set_action(cx, i, "squash"),
        ),
        (
            "git.rebase_fixup",
            "In a rebase todo list (`git.rebase_interactive`): meld the commit at point into the previous \
             one, dropping its message.",
            |cx, i, _| set_action(cx, i, "fixup"),
        ),
        (
            "git.rebase_squish",
            "In a rebase todo list (`git.rebase_interactive`): meld the commit at point into the previous \
             one, editing the message (`fixup -c`).",
            |cx, i, _| set_action(cx, i, "fixup -c"),
        ),
        (
            "git.rebase_noop",
            "In a rebase todo list (`git.rebase_interactive`): add a noop line below point.",
            noop_line,
        ),
        (
            "git.rebase_merge_toggle_editmsg",
            "In a rebase todo list (`git.rebase_interactive`): toggle whether the merge at point edits its \
             message: -c or -C.",
            merge_toggle_editmsg,
        ),
        (
            "git.rebase_alter",
            "In a rebase todo list (`git.rebase_interactive`): meld the commit at point into the previous \
             one, keeping only its message.",
            |cx, i, _| set_action(cx, i, "fixup -C"),
        ),
        (
            "git.rebase_drop",
            "In a rebase todo list (`git.rebase_interactive`): drop the commit at point.",
            |cx, i, _| set_action(cx, i, "drop"),
        ),
        (
            "git.rebase_kill_line",
            "In a rebase todo list (`git.rebase_interactive`): comment the todo line at point out, or in \
             again.",
            kill_line,
        ),
        (
            "git.rebase_break",
            "In a rebase todo list (`git.rebase_interactive`): add a break line below point.",
            break_line,
        ),
        (
            "git.rebase_move_up",
            "In a rebase todo list (`git.rebase_interactive`): move the todo line at point up.",
            |cx, i, _| move_line(cx, i, true),
        ),
        (
            "git.rebase_move_down",
            "In a rebase todo list (`git.rebase_interactive`): move the todo line at point down.",
            |cx, i, _| move_line(cx, i, false),
        ),
    ];
    for (name, doc, run) in actions {
        reg.command(CommandDef::at(
            StaticPlace::Modes(&["git-rebase-plan"]),
            name,
            doc,
            Handler::Sync(run),
        ))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebase_futures_leave_room_for_polling_on_the_core_stack() {
        fn check_bytes<F>(
            _: fn(&'static AsyncCx, &'static Invocation, &'static RepoHandle, &'static str) -> F,
        ) -> usize {
            size_of::<F>()
        }
        fn command_bytes<F>(_: fn(AsyncCx, Invocation, Args) -> F) -> usize {
            size_of::<F>()
        }
        // The command is boxed after construction. The rewrite check must not embed
        // the three Git reads in it, or carry them through the cancellation waits.
        let check = check_bytes(Plan::rewrite);
        let edit = command_bytes(|c, i, _| one_commit(c, i, "edit", "Edit commit"));
        let interactive = command_bytes(interactive);
        let subset = command_bytes(subset);
        eprintln!("future bytes: rewrite {check}, edit {edit}, interactive {interactive}, subset {subset}");
        assert!(check < 4096);
        assert!(edit.max(interactive).max(subset) < 64 * 1024);
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "a test runs the editor as git would, on a scratch file of its own"
    )]
    fn edited(editor: &str, todo: &str) -> Option<String> {
        let dir = std::env::temp_dir().join(format!("ned-todo-{}-{}", std::process::id(), todo.len()));
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        let file = dir.join("git-rebase-todo");
        std::fs::write(&file, todo).expect("the todo list");
        // Git for Windows puts its own shell tools first on PATH.
        let status = std::process::Command::new(ned_platform::test_tools::posix_sh())
            .envs(ned_platform::test_tools::posix_env())
            .arg("-c")
            .arg(format!("{editor} \"$@\""))
            .arg(editor)
            .arg(&file)
            .stderr(std::process::Stdio::null())
            .status()
            .expect("sh runs");
        let out = std::fs::read_to_string(&file).expect("the list after");
        std::fs::remove_dir_all(&dir).expect("the scratch directory goes");
        status.success().then_some(out)
    }

    #[test]
    fn label_rename_stops_at_a_redefinition_and_skips_subjects() {
        let mut todo =
            "label old\nt old\nmerge -C 1122334 older old # old\nexec echo old\n# m old\nl old\nm old\n"
                .to_owned();
        let uses = label_uses(&Text::from(todo.as_str()), 1, "old", "new-name").expect("unused name");
        for (range, with) in uses.into_iter().rev() {
            todo.replace_range(range, &with);
        }
        assert_eq!(
            todo,
            "label old\nt new-name\nmerge -C 1122334 older new-name # old\nexec echo old\n# m new-name\nl old\nm old\n"
        );
    }

    #[test]
    fn label_rename_preserves_both_operands_bindings() {
        for (plan, after) in [
            ("label side\nlabel topic\nmerge -C 123 side topic\n", 1),
            ("l topic\nl side\nt topic\n", 2),
            ("label side\nl side\nmerge other topic # side\n", 1),
        ] {
            assert!(label_uses(&Text::from(plan), after, "side", "topic").is_none());
        }
        let plan = Text::from("l side\nm side # topic\nl topic\nt topic\n");
        assert!(label_uses(&plan, 1, "side", "topic").is_some());
    }

    #[test]
    fn merge_options_and_labels_are_separate_from_the_message() {
        let mut line = "merge -C 1122334 side # git -c option".to_owned();
        line.replace_range(rebase_faces::target(&line).expect("label"), "topic");
        line.replace_range(rebase_faces::merge_flag(&line).expect("flag"), "-c");
        assert_eq!(line, "merge -c 1122334 topic # git -c option");
        assert_eq!(todo_line(&line).and_then(|t| t.oid).as_deref(), Some("1122334"));
    }

    #[test]
    fn comment_toggles_round_trip_all_instructions_with_gits_prefix() {
        let prefix = comment_prefix(&Text::from("; p, pick <commit> = use commit\n"));
        for line in [
            "p 1234 subject",
            "merge -C 1234 side # subject",
            "break",
            "exec make",
            "noop",
        ] {
            let off = rewrite_action(line, &prefix, None).expect("instruction");
            assert_eq!(off, format!("; {line}"));
            assert_eq!(rewrite_action(&off, &prefix, None).as_deref(), Some(line));
        }
    }

    #[test]
    fn only_the_new_fixup_moves() {
        let todo = "pick abcd Chosen\npick 1234 Later\npick 2234 fixup! Later\npick 3333 fixup! Chosen\n";
        let editor = fold_editor("abcd1234", "3333abcd", "fixup");
        assert_eq!(
            edited(&editor, todo).as_deref(),
            Some("pick abcd Chosen\nfixup 3333abcd\npick 1234 Later\npick 2234 fixup! Later\n")
        );
    }

    #[test]
    fn the_one_commit_editor_changes_that_commits_line_only() {
        let commit = "6e20be4f00000000000000000000000000000000";
        let todo = "pick 785249b M1 on main\npick 6e20be4 C on feat\npick 1111111 later\n\n# pick 6e20be4\n";
        assert_eq!(
            edited(&line_editor(commit, "drop"), todo).as_deref(),
            Some("pick 785249b M1 on main\ndrop 6e20be4 C on feat\npick 1111111 later\n\n# pick 6e20be4\n")
        );
        let merge = "m -C 6e20be4 side # message\n";
        assert_eq!(
            edited(&line_editor(commit, "drop"), merge).as_deref(),
            Some("drop 6e20be4\n")
        );
        assert_eq!(
            edited(&line_editor(commit, "reword"), merge).as_deref(),
            Some("m -c 6e20be4 side # message\n")
        );
        assert_eq!(
            edited(&line_editor(commit, "edit"), merge),
            Some(format!("{merge}break\n"))
        );
        let short = "p 785249b one\np 6e20be4  two  spaces\n";
        assert_eq!(
            edited(&line_editor(commit, "edit"), short).as_deref(),
            Some("p 785249b one\nedit 6e20be4  two  spaces\n"),
            "abbreviated commands, the subject kept as it is"
        );
        assert_eq!(
            edited(&line_editor(commit, "reword"), "pick 785249b only\n"),
            None,
            "no line names the commit: the editor fails, and git stops"
        );
    }

    #[test]
    fn a_todo_list_lies_in_the_git_directory_of_its_worktree() {
        let worktree = |file| worktree_of(git_dir_of(Path::new(file)).expect("a git directory"));
        assert_eq!(
            worktree("/w/repo/.git/rebase-merge/git-rebase-todo"),
            Some(PathBuf::from("/w/repo"))
        );
        assert_eq!(
            worktree("/w/repo/.git/worktrees/linked/rebase-merge/git-rebase-todo"),
            None,
            "a linked worktree is not the main one"
        );
    }
}
