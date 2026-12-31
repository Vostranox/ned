// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::sync::Arc;

use ned_core::command::Args;
use ned_core::{AsyncCx, CmdError, CmdResult, Invocation};
use ned_git::cli::Invocation as GitInvocation;
use ned_git::repo::class::Classes;
use ned_git::{NetworkOp, RepoHandle, WriteOp};
use ned_platform::fs::{Bytes, Vfs, if_present};

use super::remotes::read_remote;
use crate::branch::{self, ref_names};
use crate::menus::RefInput;
use crate::menus::{self, choose, choose_ref, read_git, read_text, repository};
use crate::remote;
use crate::safety::{self, Plan, commit_of, run_git_if};

pub(super) async fn branch_orphan(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let names = ref_names(&repo).await?;
    let mut candidates = vec!["HEAD".to_owned()];
    candidates.extend(names.all());
    let start = choose_ref(
        &core,
        &inv,
        "Create and checkout orphan branch starting at",
        &candidates,
        names.current.as_deref(),
        RefInput::Revision,
    )
    .await?;
    let name = read_text(&core, &inv, "Name for new branch: ", "", None).await?;
    let name = name.trim();
    if name.is_empty() {
        return Err(CmdError::user("No name for the new branch"));
    }
    branch::checkout(&core, &inv, &repo, branch::Target::Orphan(name, &start)).await
}

pub(super) async fn checkout_remote_ref(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let remote = read_remote(&core, &inv, &repo, "Checkout ref from remote").await?;
    core.update(|cx| cx.editor().message("Fetching list of remote refs..."))?;
    let listed = remote::network_outcome(&core, &inv, &repo, NetworkOp::ls_remote(&remote)).await?;
    let refs: Vec<_> = remote::listed_refs(&String::from_utf8_lossy(&listed.output.stdout))
        .map(str::to_owned)
        .collect();
    let point = crate::point::AtPoint::read(&core, &inv)?;
    let config = menus::read_config(&repo).await?;
    let default = point
        .remote_ref(config.remotes(), &remote)
        .map(|(kind, name)| match kind {
            crate::status::RefKind::Tag => format!("refs/tags/{name}"),
            _ => format!("refs/heads/{name}"),
        })
        .filter(|r| refs.contains(r));
    let wanted = choose(
        &core,
        &inv,
        "Fetch and checkout ref",
        &refs,
        default.as_deref(),
        false,
    )
    .await?;
    let fetch = remote::fetch_argv(&[], &remote, &[&wanted]);
    remote::network(&core, &inv, &repo, NetworkOp::raw(&remote, Classes::REFS, fetch)).await?;
    branch::checkout(&core, &inv, &repo, branch::Target::Detached("FETCH_HEAD")).await
}

fn reflog_path(repo: &RepoHandle, name: &str) -> std::path::PathBuf {
    repo.paths().common_dir.join("logs").join(name)
}

async fn reflog(vfs: &dyn Vfs, repo: &RepoHandle, name: &str) -> Result<Option<Bytes>, CmdError> {
    if_present(vfs.read(&reflog_path(repo, name)).await)
        .map_err(|err| CmdError::user(format!("Cannot read the reflog of {name}: {err}")))
}

/// The ref may go only with the log we copied, or with no log if we never wrote one.
fn with_reflog(core: &AsyncCx, plan: Plan, name: &str, log: Option<Bytes>) -> Plan {
    let vfs = Arc::clone(&core.services().vfs);
    let name = name.to_owned();
    plan.also(move |repo| {
        let (vfs, name, log) = (Arc::clone(&vfs), name.clone(), log.clone());
        Box::pin(async move {
            if reflog(&*vfs, &repo, &name).await? != log {
                return Err(CmdError::UserLiteral(
                    format!("The reflog of {name} changed meanwhile").into(),
                ));
            }
            Ok(())
        })
    })
}

/// Create the new log exclusively. A writer that got there first owns it.
async fn copy_reflog(core: &AsyncCx, repo: &RepoHandle, new: &str, log: Bytes) -> CmdResult {
    let vfs = &core.services().vfs;
    let to = reflog_path(repo, new);
    let copied = async {
        if let Some(dir) = to.parent() {
            vfs.create_dir_all(dir).await?;
        }
        vfs.write_exclusive(&to, log, None).await
    };
    copied
        .await
        .map_err(|err| CmdError::user(format!("Cannot copy the reflog to {new}: {err}")))
}

fn config_section(name: &str) -> String {
    match name.strip_prefix("refs/heads/") {
        Some(branch) => format!("branch.{branch}"),
        None => format!("ned-shelved.{}", name.trim_start_matches("refs/shelved/")),
    }
}

/// Compare keys and values byte for byte, including repeated and valueless entries.
async fn settings(repo: &RepoHandle, section: &str) -> Result<Vec<Vec<u8>>, CmdError> {
    let config = menus::read_git_bytes(repo, &["config", "--local", "-z", "--list"]).await?;
    Ok(config
        .split(|b| *b == 0)
        .filter_map(|entry| {
            let key = entry.split(|b| *b == b'\n').next()?;
            let dot = key.iter().rposition(|b| *b == b'.')?;
            (&key[..dot] == section.as_bytes()).then(|| entry[dot..].to_vec())
        })
        .collect())
}

fn with_settings(plan: Plan, section: String, expected: Vec<Vec<u8>>) -> Plan {
    let expected = Arc::new((section, expected));
    plan.also(move |repo| {
        let expected = Arc::clone(&expected);
        Box::pin(async move {
            let (section, entries) = &*expected;
            if settings(&repo, section).await? != *entries {
                return Err(CmdError::UserLiteral(
                    format!("{section} changed meanwhile").into(),
                ));
            }
            Ok(())
        })
    })
}

/// A freshly created branch has just one reflog entry, from the null oid.
pub(crate) async fn creation_log(core: &AsyncCx, repo: &RepoHandle, name: &str, tip: &str) -> Option<Bytes> {
    let log = reflog(&*core.services().vfs, repo, name).await.ok()??;
    let start = format!("{} {tip} ", "0".repeat(tip.len()));
    (log.starts_with(start.as_bytes()) && log.split_inclusive(|b| *b == b'\n').count() == 1).then_some(log)
}

/// The abort can append one reset at the same tip. Keep all other history and
/// any configuration someone added while the message was open.
pub(crate) async fn after_pick_abort(
    core: &AsyncCx,
    repo: &RepoHandle,
    name: &str,
    tip: &str,
    created: &Bytes,
    plan: Plan,
) -> Option<Plan> {
    let log = reflog(&*core.services().vfs, repo, name).await.ok()??;
    let extra = log.strip_prefix(created.as_ref())?;
    if !extra.is_empty()
        && (!extra.starts_with(format!("{tip} {tip} ").as_bytes())
            || extra.split_inclusive(|b| *b == b'\n').count() != 1)
    {
        return None;
    }
    let section = config_section(name);
    let entries = settings(repo, &section).await.ok()?;
    if !entries.is_empty() {
        return None;
    }
    let plan = with_settings(plan, section, entries);
    Some(with_reflog(core, plan, name, Some(log)))
}

/// Moves `old` to `new` with its reflog and settings. Both refs must still hold `tip` when the source goes.
async fn move_ref(
    core: &AsyncCx,
    repo: &RepoHandle,
    (old, new, tip): (&str, &str, &str),
    plan: Plan,
) -> CmdResult {
    // Git still appends to an existing log when automatic log creation is off.
    let create = ["-c", "core.logAllRefUpdates=false", "update-ref", new, tip, ""];
    let creating = with_reflog(core, plan.clone(), new, None);
    run_git_if(core, repo, Classes::REFS, &create, creating).await?;
    let mut copied = None;
    let (from, to) = (config_section(old), config_section(new));
    let mut renamed = None;
    let moved = async {
        let plan = plan.names(new, Some(tip));
        plan.check(repo).await?;
        if let Some(log) = reflog(&*core.services().vfs, repo, old).await? {
            copy_reflog(core, repo, new, log.clone()).await?;
            copied = Some(log);
        }
        let plan = with_reflog(core, plan, old, copied.clone());
        let plan = with_reflog(core, plan, new, copied.clone());
        // Branch deletion removes the entire config section. Move it intact, including repeated keys.
        let entries = settings(repo, &from).await?;
        if !entries.is_empty() {
            let args = ["config", "--local", "--rename-section", &from, &to];
            run_git_if(core, repo, Classes::CONFIG, &args, plan.clone()).await?;
            renamed = Some(entries);
        }
        if let Some(branch) = old.strip_prefix("refs/heads/") {
            branch::force_delete(core, repo, branch, plan).await
        } else {
            let commands = format!("verify {new} {tip}\ndelete {old} {tip}\n");
            branch::update_refs(core, repo, plan, None, commands).await
        }
    };
    let Err(err) = moved.await else {
        return Ok(());
    };
    let undone = undo_move(core, repo, (old, new, tip), copied, renamed).await;
    match undone {
        Ok(()) => Err(err),
        Err(undo) => Err(CmdError::UserLiteral(format!("{err}. {undo}").into())),
    }
}

/// Recovery uses the write lane's own token so quitting the command cannot cancel its cleanup.
async fn undo_move(
    core: &AsyncCx,
    repo: &RepoHandle,
    (old, new, tip): (&str, &str, &str),
    copied: Option<Bytes>,
    renamed: Option<Vec<Vec<u8>>>,
) -> CmdResult {
    let (source, dest) = futures_util::try_join!(commit_of(repo, old), commit_of(repo, new))?;
    if dest.is_none() && renamed.is_none() {
        return Ok(());
    }
    let now = source.ok_or_else(|| CmdError::UserLiteral(format!("{new} stays").into()))?;
    let short = crate::status::short_oid(tip);
    let plan = Plan::new(format!("{new} stays")).names(old, Some(&now)).contains(
        &now,
        tip,
        format!("{old} no longer contains {short}"),
    );
    let plan = match (dest.is_some(), new.strip_prefix("refs/heads/")) {
        (true, Some(branch)) => plan.free(branch, tip),
        (true, None) => plan.names(new, Some(tip)),
        (false, _) => plan.names(new, None),
    };
    let plan = with_reflog(core, plan, new, dest.as_ref().and(copied));
    if let Some(entries) = renamed {
        let (from, to) = (config_section(new), config_section(old));
        let args = ["config", "--local", "--rename-section", &from, &to];
        let op = WriteOp::raw(GitInvocation::new(Classes::CONFIG, args));
        let guard = with_settings(plan.clone(), from, entries);
        repo.write(op.only_if(guard.still(repo)))
            .await
            .map_err(crate::sections::git_error)?;
    }
    if dest.is_some() {
        let commands = format!("verify {old} {now}\noption no-deref\ndelete {new} {tip}\n");
        let op = branch::ref_transaction(repo, plan, None, commands);
        repo.write(op).await.map_err(crate::sections::git_error)?;
    }
    Ok(())
}

pub(super) async fn branch_shelve(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let names = ref_names(&repo).await?;
    let others: Vec<String> = names
        .local
        .iter()
        .filter(|b| names.current.as_ref() != Some(b))
        .cloned()
        .collect();
    let branch = choose_ref(
        &core,
        &inv,
        "Shelve branch",
        &others,
        None,
        RefInput::AnyLocalBranch,
    )
    .await?;
    let old = format!("refs/heads/{branch}");
    let tip = safety::tip_of(&repo, &old).await?;
    let plan = Plan::new("nothing was shelved").free(&branch, &tip);
    let date = read_git(&repo, &["log", "-1", "--format=%cs", &tip]).await?;
    let new = format!("refs/shelved/{}-{branch}", date.trim());
    move_ref(&core, &repo, (&old, &new, &tip), plan).await
}

/// Shelved names start with the tip's committer date in `YYYY-MM-DD-` form.
pub(super) fn unshelved_name(shelved: &str) -> &str {
    let bytes = shelved.as_bytes();
    let dated = bytes.len() > 11
        && bytes[..10].iter().enumerate().all(|(i, b)| {
            if i == 4 || i == 7 {
                *b == b'-'
            } else {
                b.is_ascii_digit()
            }
        })
        && bytes[10] == b'-';
    if dated { &shelved[11..] } else { shelved }
}

pub(super) async fn branch_unshelve(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let listed = read_git(&repo, &["for-each-ref", "--format=%(refname)", "refs/shelved"]).await?;
    let shelved: Vec<String> = listed
        .lines()
        .rev()
        .filter_map(|r| r.strip_prefix("refs/shelved/"))
        .map(str::to_owned)
        .collect();
    if shelved.is_empty() {
        return Err(CmdError::user("No shelved branches"));
    }
    let branch = choose_ref(
        &core,
        &inv,
        "Unshelve branch",
        &shelved,
        None,
        RefInput::LocalBranch,
    )
    .await?;
    let old = format!("refs/shelved/{branch}");
    let new = format!("refs/heads/{}", unshelved_name(&branch));
    let tip = safety::tip_of(&repo, &old).await?;
    let plan = Plan::new("nothing was unshelved").names(&old, Some(&tip));
    move_ref(&core, &repo, (&old, &new, &tip), plan).await
}
