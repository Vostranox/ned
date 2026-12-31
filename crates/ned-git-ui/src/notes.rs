// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Git notes use `NOTES_EDITMSG`. Finishing with empty text removes the note.
//! Cancelling leaves it untouched.

use ned_core::command::Args;
use ned_core::keymap::map::{Predicate, define_predicate};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, CmdResult, Invocation};
use ned_git::repo::class::Classes;
use ned_git::{NetworkOp, RepoHandle};

use crate::menus::{self, args_of, read_config, read_git, read_text, repository, run_git};
use crate::process_buffer;
use crate::suffixes::{arg_value, register};
use crate::{rebase, remote, revision};

const MENU: &str = "git.notes";

const PUSH_MENU: &str = "git.push";

async fn notes_menu(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    menus::open(&core, &inv, MENU).await
}

async fn read_object(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    prompt: &str,
) -> Result<String, CmdError> {
    let rev = revision::read_rev(core, inv, repo, &format!("{prompt}: "), None).await?;
    // An annotated tag can have a note distinct from its commit's.
    crate::safety::object_with_cancel(repo, &*rev, &inv.cancel)
        .await?
        .ok_or_else(|| CmdError::user(format!("{rev} names no commit")))
}

fn notes_argv(args: &[String], subcommand: &str, rest: &[&str]) -> Vec<String> {
    let mut argv = vec!["notes".to_owned()];
    argv.extend(arg_value(args, "--ref=").map(|r| format!("--ref={r}")));
    argv.push(subcommand.to_owned());
    // Direct commands can inherit saved switches without going through the menu.
    argv.extend(args.iter().filter(|a| *a == "--dry-run").cloned());
    argv.extend(rest.iter().map(|s| (*s).to_owned()));
    argv
}

async fn notes_edit(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let args = args_of(&core, &inv, MENU)?;
    let repo = repository(&core, &inv).await?;
    let object = read_object(&core, &inv, &repo, "Edit notes").await?;
    let argv = notes_argv(&args, "edit", &[&object]);
    rebase::run_with_editor(&core, &repo, Classes::REFS, &argv).await
}

async fn notes_remove(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let args = args_of(&core, &inv, MENU)?;
    let repo = repository(&core, &inv).await?;
    let object = read_object(&core, &inv, &repo, "Remove notes").await?;
    let argv = notes_argv(&args, "remove", &[&object]);
    run_git(&core, &repo, Classes::REFS, &argv).await.map(drop)
}

async fn merge_step(core: &AsyncCx, repo: &RepoHandle, args: &[String], rest: &[&str]) -> CmdResult {
    let argv = notes_argv(args, "merge", rest);
    run_git(core, repo, Classes::REFS | Classes::WORKTREE, &argv)
        .await
        .map(drop)
}

/// Git leaves conflicts in `NOTES_MERGE_WORKTREE` until the user commits or aborts the merge.
async fn notes_merge(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let args = args_of(&core, &inv, MENU)?;
    let repo = repository(&core, &inv).await?;
    let wanted = read_text(&core, &inv, "Merge reference: ", "", None).await?;
    if wanted.is_empty() {
        return Ok(());
    }
    let strategy = arg_value(&args, "--strategy=").map(|s| format!("--strategy={s}"));
    let mut rest: Vec<&str> = strategy.iter().map(String::as_str).collect();
    rest.extend(["--", wanted.as_str()]);
    merge_step(&core, &repo, &args, &rest).await
}

async fn notes_merge_commit(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    merge_step(&core, &repo, &[], &["--commit"]).await
}

async fn notes_merge_abort(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    merge_step(&core, &repo, &[], &["--abort"]).await
}

async fn notes_prune(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let args = args_of(&core, &inv, MENU)?;
    let repo = repository(&core, &inv).await?;
    if args.iter().any(|a| a == "--dry-run") {
        core.update(|cx| process_buffer::show(cx, &repo).map(drop))??;
    }
    let argv = notes_argv(&args, "prune", &[]);
    run_git(&core, &repo, Classes::REFS, &argv).await.map(drop)
}

async fn push_notes(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let args = args_of(&core, &inv, PUSH_MENU)?;
    let (notes, asker) = menus::lookup_choices(&core, &inv, "Reading notes refs", async {
        let repo = repository(&core, &inv).await?;
        let listed = read_git(
            &repo,
            &["for-each-ref", "--format=%(refname:strip=2)", "refs/notes/"],
        )
        .await?;
        let refs: Vec<String> = listed.lines().map(str::to_owned).collect();
        if refs.is_empty() {
            return Ok(None);
        }
        let default = read_config(&repo)
            .await?
            .get("core.notesRef")
            .map(|r| r.strip_prefix("refs/notes/").unwrap_or(r).to_owned())
            .or_else(|| refs.iter().any(|r| r == "commits").then(|| "commits".to_owned()));
        Ok(Some((repo, refs, default)))
    })
    .await?;
    let Some((repo, refs, default)) = notes else {
        return Ok(());
    };
    let name =
        menus::choose_with_history(&core, asker, "Push notes", &refs, default.as_deref(), true, None).await?;
    // The offered suffix can itself start with refs/heads/.
    let notes_ref = format!("refs/notes/{name}");
    let remote = {
        let (ctx, asker) =
            menus::lookup_choices(&core, &inv, "Reading push remotes", remote::repo_context(&repo)).await?;
        match ctx.config.remotes() {
            [] => return Err(CmdError::user("No remote to push to")),
            [only] if ctx.config.usable(only, remote::Direction::Push) => only.clone(),
            _ => {
                let prompt = format!("Push {notes_ref} to remote");
                remote::read_destination_as(&core, &inv, asker, &ctx, remote::Direction::Push, &prompt)
                    .await?
            }
        }
    };
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    remote::network(&core, &inv, &repo, NetworkOp::push(&remote, &[&notes_ref], &args)).await
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    define_predicate(
        reg,
        "git_notes_dry_run",
        Predicate::Key(|ctx| {
            ned_core::menu::top(ctx.editor()).is_some_and(|m| m.args.iter().any(|a| &**a == "--dry-run"))
        }),
    )?;
    register(
        reg,
        &[
            (
                "git.notes",
                "Show the notes menu: edit, remove, merge and prune the notes of commits.",
                |c, i, a| Box::pin(notes_menu(c, i, a)),
            ),
            (
                "git.notes_edit",
                "Edit the note of a commit (the one at point by default).",
                |c, i, a| Box::pin(notes_edit(c, i, a)),
            ),
            (
                "git.notes_remove",
                "Remove the note of a commit (the one at point by default).",
                |c, i, a| Box::pin(notes_remove(c, i, a)),
            ),
            (
                "git.notes_merge",
                "Merge a notes ref into the current notes ref.",
                |c, i, a| Box::pin(notes_merge(c, i, a)),
            ),
            (
                "git.notes_merge_commit",
                "Commit the notes merge whose conflicts were resolved.",
                |c, i, a| Box::pin(notes_merge_commit(c, i, a)),
            ),
            (
                "git.notes_merge_abort",
                "Abort the notes merge in progress.",
                |c, i, a| Box::pin(notes_merge_abort(c, i, a)),
            ),
            (
                "git.notes_prune",
                "Remove the notes of objects that no longer exist.",
                |c, i, a| Box::pin(notes_prune(c, i, a)),
            ),
            (
                "git.push_notes",
                "Push a notes ref to a remote. The remote prompt defaults to the remote at point.",
                |c, i, a| Box::pin(push_notes(c, i, a)),
            ),
        ],
    )
}
