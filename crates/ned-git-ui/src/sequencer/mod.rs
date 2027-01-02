// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Cherry-pick, revert and reset. A move picks onto the destination before removing anything
//! from the source. Quit can cancel the move up to its first write.

use ned_base::CancelToken;
use ned_core::command::Args;
use ned_core::compare::base::short_rev;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Handler, Invocation};
use ned_git::RepoHandle;
use ned_git::WriteOp;
use ned_git::cli::Invocation as GitInvocation;
use ned_git::parse::sequencer::{Sequence, SequenceKind};
use ned_git::repo::class::Classes;

use crate::AsyncRun;
use crate::branch::{self, RefNames, ref_names};
use crate::menus::RefInput;
use crate::menus::{self, args_of, choose_ref, read_git, read_text, repository};
use crate::message_mode;
use crate::rebase::{self, REBASE};
use crate::revision::is_full_oid;
use crate::safety::{self, Discard, Head, Loss, Plan, checking, run_git_if};
use crate::stash_cleanup::changed_paths;

pub(crate) mod apply;

const CHERRY_MENU: &str = "git.cherry_pick";

const REVERT_MENU: &str = "git.revert";

const RESET_MENU: &str = "git.reset";

const SEQUENCE: Classes = REBASE;

/// Git takes the last edit switch.
fn edit(args: &[String]) -> bool {
    args.iter()
        .rev()
        .find_map(|arg| match arg.as_str() {
            "-e" | "--edit" => Some(true),
            "--no-edit" => Some(false),
            _ => None,
        })
        .unwrap_or(false)
}

/// Check before switching branches. Even one argument can name a range needing several edits.
async fn pick_argv(
    core: &AsyncCx,
    repo: &RepoHandle,
    mut argv: Vec<String>,
    commits: &[String],
) -> Result<Vec<String>, CmdError> {
    if edit(&argv) && core.read(|r| rebase::editor_env(r.editor(), repo).is_none())? {
        let [commit] = commits else {
            return Err(CmdError::user(
                "Without ned-edit, ned can edit only one message at a time",
            ));
        };
        argv.push(safety::chosen_commit(repo, commit).await?);
    } else {
        argv.extend_from_slice(commits);
    }
    Ok(argv)
}

async fn run_editing(
    core: &AsyncCx,
    repo: &RepoHandle,
    argv: &[String],
    plan: Plan,
) -> Result<(), crate::process_buffer::RunError> {
    if edit(argv) {
        let (editor, mode) = core
            .read(|r| crate::commit::message_editor(r.editor(), repo))
            .map_err(CmdError::from)?;
        let inv = GitInvocation::new(SEQUENCE | Classes::EDITOR, argv.iter().map(String::as_str));
        let (op, wait) = WriteOp::with_editor(inv, "GIT_EDITOR", editor);
        return crate::commit::run_edited(core, repo, op.only_if(plan.still(repo)), wait, mode).await;
    }
    rebase::run_sequenced(core, repo, argv, "true", plan).await
}

/// Newest first so a revert undoes each commit before the one it builds on.
async fn read_commits(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    prompt: &str,
) -> Result<Vec<String>, CmdError> {
    let commits = core.update(|cx| crate::suffixes::region_newest_first(cx, inv, |_| true))?;
    if !commits.is_empty() {
        return Ok(commits.iter().map(ToString::to_string).collect());
    }
    let names = ref_names(repo).await?;
    let rev = choose_ref(core, inv, prompt, &names.all(), None, RefInput::Revision).await?;
    Ok(vec![rev])
}

/// [`read_commits`] oldest first, the order that applies them again.
async fn read_picks(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    prompt: &str,
) -> Result<Vec<String>, CmdError> {
    let mut commits = read_commits(core, inv, repo, prompt).await?;
    commits.reverse();
    Ok(commits)
}

async fn not_sequencing(repo: &RepoHandle) -> CmdResult {
    if matches!(
        rebase::sequence_kind(repo).await?,
        Some(SequenceKind::CherryPick | SequenceKind::Revert)
    ) {
        return Err(CmdError::user("A cherry-pick or revert is in progress"));
    }
    Ok(())
}

async fn sequencing(repo: &RepoHandle) -> Result<(&'static str, Sequence), CmdError> {
    if let Some(sequence) = repo.sequence().await.map_err(crate::sections::git_error)? {
        match sequence.kind {
            SequenceKind::CherryPick => return Ok(("cherry-pick", sequence)),
            SequenceKind::Revert => return Ok(("revert", sequence)),
            _ => {}
        }
    }
    Err(CmdError::user("No cherry-pick or revert in progress"))
}

/// Keep the menu switches, including the edit request, while the user chooses commits.
async fn pick(core: &AsyncCx, inv: &Invocation, command: &[&str], menu: &str, prompt: &str) -> CmdResult {
    let args = args_of(core, inv, menu)?;
    let repo = repository(core, inv).await?;
    not_sequencing(&repo).await?;
    let commits = if menu == CHERRY_MENU {
        read_picks(core, inv, &repo, prompt).await?
    } else {
        read_commits(core, inv, &repo, prompt).await?
    };
    let mut argv: Vec<String> = command.iter().map(|s| (*s).to_owned()).collect();
    argv.extend(args);
    crate::option_readers::remember_targets(core, &repo, &commits, &inv.cancel).await?;
    if argv.iter().any(|arg| arg == "--no-commit") {
        return apply::start(core, inv, &repo, &argv, &commits).await;
    }
    let argv = checking(core, inv, pick_argv(core, &repo, argv, &commits)).await?;
    let plan = Plan::new("nothing was applied").replay(core, None, &commits, menu == REVERT_MENU);
    run_editing(core, &repo, &argv, plan).await.map_err(|e| e.error)
}

async fn finish_picks(core: &AsyncCx, repo: &RepoHandle, command: &str) -> CmdResult {
    // A successful revert -n leaves REVERT_HEAD. Continuing it would commit the entire index.
    if command == "revert"
        && let Some(seq) = repo.sequence().await.map_err(crate::sections::git_error)?
        && seq.kind == SequenceKind::Revert
        && seq.todo.is_empty()
    {
        let quit = Plan::new("the revert was left alone").resume(core, seq)?;
        run_git_if(core, repo, SEQUENCE, &["revert", "--quit"], quit).await?;
    }
    Ok(())
}

async fn cherry_copy(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    pick(&core, &inv, &["cherry-pick"], CHERRY_MENU, "Cherry-pick").await
}

async fn cherry_apply(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    pick(
        &core,
        &inv,
        &["cherry-pick", "--no-commit"],
        CHERRY_MENU,
        "Apply changes from commit",
    )
    .await
}

async fn branch_tip(repo: &RepoHandle, branch: &str) -> Result<String, CmdError> {
    let rev = format!("refs/heads/{branch}^{{commit}}");
    let tip = read_git(repo, &["rev-parse", "--verify", &rev]).await?;
    Ok(tip.trim().to_owned())
}

/// Pin the picks before the branch prompts so a moving ref can't change which commits move.
async fn commit_ids(repo: &RepoHandle, revs: &[String]) -> Result<Vec<String>, CmdError> {
    if let [rev] = revs {
        return Ok(vec![safety::chosen_commit(repo, rev).await?]);
    }
    let mut args = vec!["rev-parse".to_owned()];
    args.extend(revs.iter().map(|rev| format!("{rev}^{{commit}}")));
    let out = read_git(repo, &args).await?;
    let ids: Vec<String> = out.lines().map(str::to_owned).collect();
    if ids.len() == revs.len() && ids.iter().all(|id| is_full_oid(id)) {
        return Ok(ids);
    }
    // A range names more than one: a move takes the commits one by one.
    let bad = revs
        .iter()
        .zip(&ids)
        .find(|(_, id)| !is_full_oid(id))
        .map_or_else(|| revs.join(" "), |(rev, _)| rev.clone());
    Err(CmdError::user(format!("{bad} names no single commit")))
}

async fn move_start(
    core: &AsyncCx,
    inv: &Invocation,
) -> Result<(RepoHandle, RefNames, Vec<String>), CmdError> {
    let args = args_of(core, inv, CHERRY_MENU)?;
    let repo = repository(core, inv).await?;
    not_sequencing(&repo).await?;
    let names = ref_names(&repo).await?;
    Ok((repo, names, args))
}

#[derive(Debug, PartialEq, Eq)]
enum Lineage {
    /// Each has one parent, the commit before it: taking them out takes out nothing else.
    Adjacent,
    /// The first is a root or a merge: no parent to move the branch back to.
    NoSingleParent,
    /// Others lie between them (a filtered log can select such commits).
    Apart,
}

/// `--no-walk=unsorted` keeps the picks oldest first so each parent can be compared to the previous pick.
async fn lineage(repo: &RepoHandle, commits: &[String]) -> Result<Lineage, CmdError> {
    let mut args = vec!["rev-list", "--no-walk=unsorted", "--parents"];
    args.extend(commits.iter().map(String::as_str));
    args.push("--");
    let out = read_git(repo, &args).await?;
    let rows: Vec<Vec<&str>> = out.lines().map(|l| l.split_whitespace().collect()).collect();
    if !matches!(rows.first().map(Vec::len), Some(2)) {
        return Ok(Lineage::NoSingleParent);
    }
    let adjacent = rows.len() == commits.len()
        && rows
            .windows(2)
            .all(|pair| matches!((pair[0].first(), pair[1].as_slice()), (Some(before), [_, parent]) if parent == before));
    Ok(if adjacent {
        Lineage::Adjacent
    } else {
        Lineage::Apart
    })
}

/// Rebasing the remaining commits would flatten merges and lose merge-only changes.
async fn merges_after(repo: &RepoHandle, tip: &str, branch_tip: &str) -> Result<bool, CmdError> {
    let range = format!("{tip}..{branch_tip}");
    let out = read_git(repo, &["rev-list", "--merges", "--max-count=1", &range, "--"]).await?;
    Ok(!out.trim().is_empty())
}

async fn reachable(
    repo: &RepoHandle,
    commit: &str,
    rev: &str,
    cancel: &CancelToken,
) -> Result<bool, CmdError> {
    menus::git_test(repo, &["merge-base", "--is-ancestor", commit, rev], cancel).await
}

/// Harvest requires commits absent from `HEAD`. Moving away requires commits reachable from it.
/// Returns the `HEAD` used for the check.
async fn assert_cherries(
    repo: &RepoHandle,
    commits: &[String],
    verb: &str,
    away: bool,
    cancel: &CancelToken,
) -> Result<String, CmdError> {
    if commits.is_empty() {
        return Err(CmdError::user("No commits to move"));
    }
    let head = read_git(repo, &["rev-parse", "--verify", "HEAD^{commit}"]).await?;
    let head = head.trim();
    for commit in commits {
        let has = reachable(repo, commit, head, cancel).await?;
        if has != away {
            let reason = if has { "reachable" } else { "not reachable" };
            let what = if commits.len() == 1 {
                "cherries that are".to_owned()
            } else {
                format!("{} because it is", short_rev(commit))
            };
            return Err(CmdError::user(format!("Cannot {verb} {what} {reason} from HEAD")));
        }
    }
    Ok(head.to_owned())
}

async fn containing(repo: &RepoHandle, commit: &str) -> Result<Vec<String>, CmdError> {
    let args = [
        "for-each-ref",
        "--format=%(refname:strip=2)",
        "--contains",
        commit,
        "refs/heads",
    ];
    let out = read_git(repo, &args).await?;
    Ok(out.lines().map(str::to_owned).collect())
}

struct Move<'a> {
    args: Vec<String>,
    /// The commits, oldest first.
    commits: &'a [String],
    /// `None` when no local branch holds the harvested commits.
    src: Option<&'a str>,
    /// Source tip already checked by `assert_cherries`, or `None` to check it here.
    checked: Option<&'a str>,
    on: &'a str,
    head: &'a str,
    dst: &'a str,
    /// Only a spin creates a new branch.
    start: Option<&'a str>,
    stay_on_dst: bool,
}

/// Rewind the source if the picks end at its tip. Otherwise replay the later commits to keep them.
async fn cherry_move(core: &AsyncCx, inv: &Invocation, repo: &RepoHandle, moved: Move<'_>) -> CmdResult {
    let Move {
        args,
        commits,
        src,
        checked,
        on,
        head,
        dst,
        start,
        stay_on_dst,
    } = moved;
    let (Some(first), Some(tip)) = (commits.first(), commits.last()) else {
        return Err(CmdError::user("No commits to move"));
    };
    let mut argv = vec!["cherry-pick".to_owned()];
    argv.extend(args);
    let argv = checking(core, inv, pick_argv(core, repo, argv, commits)).await?;
    let original = Head {
        branch: Some(on.to_owned()),
        commit: Some(head.to_owned()),
    };
    let (mut plan, src_tip) = checking(core, inv, async {
        let src_tip = match src {
            Some(src) => Some(source_checked(repo, commits, src, checked, &inv.cancel).await?),
            None => None,
        };
        crate::option_readers::remember_targets(core, repo, commits, &inv.cancel).await?;
        // Another program may have checked out another branch while the move asked or checked.
        let mut plan = Plan::new("nothing was moved").head(&original);
        if let (Some(src), Some(tip)) = (src.filter(|src| *src != on), &src_tip) {
            plan = plan.free(src, tip);
        }
        Ok((plan, src_tip))
    })
    .await?;
    let keep = format!("{first}^");
    let mut destination = None;
    let mut created = None;
    if on != dst {
        // Resolve relative revisions while HEAD still names the source branch.
        let tip = match start {
            Some(rev) => safety::chosen_commit(repo, rev).await?,
            None => branch_tip(repo, dst).await?,
        };
        let switch = if start.is_some() {
            branch::switch_argv(repo, &["--no-overwrite-ignore", "-c", dst, &tip]).await?
        } else {
            plan = plan.names(&format!("refs/heads/{dst}"), Some(&tip));
            branch::switch_local(repo, dst).await?
        };
        let checkout = plan.replay(core, Some(&tip), commits, false);
        run_git_if(core, repo, SEQUENCE, &switch, checkout).await?;
        if start.is_some() && edit(&argv) {
            created = crate::suffixes::creation_log(core, repo, &format!("refs/heads/{dst}"), &tip).await;
        }
        let into = Head {
            branch: Some(dst.to_owned()),
            commit: Some(tip),
        };
        plan = Plan::new("nothing was picked").head(&into);
        destination = Some(into);
    }
    if let Err(err) = run_editing(core, repo, &argv, plan.replay(core, None, commits, false)).await {
        if let Some(into) = &destination
            && matches!(
                err.cause.as_deref(),
                Some(ned_git::GitError::EditCancelled { .. })
            )
            && let Some(abort) = Plan::new("nothing was aborted")
                .head(into)
                .names(&format!("refs/heads/{on}"), Some(head))
                .cancelled_pick(core, repo, first)
                .await?
            && let Some(tip) = &into.commit
        {
            let name = format!("refs/heads/{dst}");
            if created.is_some() && created != crate::suffixes::creation_log(core, repo, &name, tip).await {
                created = None;
            }
            run_git_if(core, repo, SEQUENCE, &["cherry-pick", "--abort"], abort).await?;
            let remove = if let Some(log) = created {
                let plan = Plan::new("the branch was left alone")
                    .head(&original)
                    .free(dst, tip);
                crate::suffixes::after_pick_abort(core, repo, &name, tip, &log, plan).await
            } else {
                None
            };
            let back = Plan::new("the checkout was left alone").index_tree(tip);
            branch::switch_back(core, repo, into, &original, back).await?;
            if let Some(remove) = remove {
                let commands =
                    format!("verify refs/heads/{on} {head}\noption no-deref\ndelete {name} {tip}\n");
                branch::update_refs(core, repo, remove, None, commands).await?;
            }
        }
        return Err(err.error);
    }
    let (Some(src), Some(src_tip)) = (src, src_tip) else {
        return Ok(());
    };
    // Recheck both branches before removing commits. The source may have advanced or the picks
    // may have landed elsewhere if `HEAD` moved.
    let plan = Plan::new(format!("the commits are on {dst} and still on {src}"))
        .on(Some(dst))
        .free(src, &src_tip);
    if *tip == src_tip {
        let message = format!("moved {} to {dst}", safety::count(commits.len(), "commit"));
        let target = format!("refs/heads/{src}");
        let argv = ["update-ref", "-m", &message, &target, &keep, tip];
        run_git_if(core, repo, Classes::REFS, &argv, plan).await?;
    } else {
        let mut replay = vec!["rebase", "--onto", &keep];
        if let Some(sign) = argv.iter().find(|arg| arg.starts_with("--gpg-sign=")) {
            replay.push(sign);
        }
        replay.extend([tip.as_str(), "--", src]);
        let plan = plan.replay(core, Some(&keep), &[format!("{tip}..{src_tip}")], false);
        run_git_if(core, repo, SEQUENCE, &replay, plan).await?;
    }
    let back = if stay_on_dst { dst } else { on };
    if branch::head_branch(repo).await?.as_deref() != Some(back) {
        let argv = branch::switch_local(repo, back).await?;
        menus::run_git(core, repo, SEQUENCE, &argv).await?;
    }
    Ok(())
}

async fn source_checked(
    repo: &RepoHandle,
    commits: &[String],
    src: &str,
    checked: Option<&str>,
    cancel: &CancelToken,
) -> Result<String, CmdError> {
    let tip = branch_tip(repo, src).await?;
    match checked {
        Some(before) if before != tip => {
            return Err(CmdError::user(format!(
                "{src} changed meanwhile: nothing was moved"
            )));
        }
        Some(_) => {}
        None => {
            for commit in commits {
                if !reachable(repo, commit, &tip, cancel).await? {
                    let what = if commits.len() == 1 {
                        "the commits"
                    } else {
                        short_rev(commit)
                    };
                    return Err(CmdError::user(format!("{src} does not contain {what}")));
                }
            }
        }
    }
    match lineage(repo, commits).await? {
        Lineage::Adjacent => {}
        Lineage::NoSingleParent => {
            let first = commits.first().map_or("", |c| short_rev(c));
            return Err(CmdError::user(format!(
                "Cannot move {first} out of {src}: it has no single parent"
            )));
        }
        Lineage::Apart => {
            return Err(CmdError::user(format!(
                "Cannot move these commits out of {src}: other commits lie between them"
            )));
        }
    }
    if let Some(last) = commits.last()
        && merges_after(repo, last, &tip).await?
    {
        return Err(CmdError::user(format!(
            "Cannot move these commits out of {src}: merges follow them"
        )));
    }
    Ok(tip)
}

fn cherries(n: usize) -> String {
    match n {
        1 => "1 cherry".to_owned(),
        _ => format!("{n} cherries"),
    }
}

async fn harvest_source(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    commits: &[String],
) -> Result<Option<String>, CmdError> {
    let Some(first) = commits.first() else {
        return Ok(None);
    };
    let branches = checking(core, inv, containing(repo, first)).await?;
    match branches.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some(one.clone())),
        _ => {
            let prompt = format!("Remove {} from branch", cherries(commits.len()));
            let branch = choose_ref(core, inv, &prompt, &branches, None, RefInput::AnyLocalBranch).await?;
            Ok(Some(branch))
        }
    }
}

async fn cherry_harvest(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let (repo, names, args) = checking(&core, &inv, move_start(&core, &inv)).await?;
    let current = names
        .current
        .clone()
        .ok_or_else(|| CmdError::user("Cannot harvest cherries while HEAD is detached"))?;
    let revs = read_picks(&core, &inv, &repo, "Harvest cherry").await?;
    let (commits, head) = checking(&core, &inv, async {
        let commits = commit_ids(&repo, &revs).await?;
        let head = assert_cherries(&repo, &commits, "harvest", false, &inv.cancel).await?;
        Ok((commits, head))
    })
    .await?;
    let src = harvest_source(&core, &inv, &repo, &commits).await?;
    cherry_move(
        &core,
        &inv,
        &repo,
        Move {
            args,
            commits: &commits,
            src: src.as_deref(),
            checked: None,
            on: &current,
            head: &head,
            dst: &current,
            start: None,
            stay_on_dst: true,
        },
    )
    .await
}

async fn cherry_donate(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let (repo, names, args) = checking(&core, &inv, move_start(&core, &inv)).await?;
    let current = names
        .current
        .clone()
        .ok_or_else(|| CmdError::user("Not on a branch"))?;
    let revs = read_picks(&core, &inv, &repo, "Donate cherry").await?;
    let (commits, head) = checking(&core, &inv, async {
        let commits = commit_ids(&repo, &revs).await?;
        let head = assert_cherries(&repo, &commits, "donate", true, &inv.cancel).await?;
        Ok((commits, head))
    })
    .await?;
    let prompt = format!("Move {} to branch", cherries(commits.len()));
    let dst = crate::merge::read_local(&core, &inv, &names, &prompt, None).await?;
    cherry_move(
        &core,
        &inv,
        &repo,
        Move {
            args,
            commits: &commits,
            src: Some(&current),
            checked: Some(&head),
            on: &current,
            head: &head,
            dst: &dst,
            start: None,
            stay_on_dst: false,
        },
    )
    .await
}

/// Spin-out returns to the original branch. Spin-off leaves the new branch checked out.
async fn cherry_spin(core: AsyncCx, inv: Invocation, stay: bool) -> CmdResult {
    let (repo, names, args) = checking(&core, &inv, move_start(&core, &inv)).await?;
    let current = names
        .current
        .clone()
        .ok_or_else(|| CmdError::user("Not on a branch"))?;
    let revs = read_picks(&core, &inv, &repo, "Move cherry").await?;
    let (commits, head) = checking(&core, &inv, async {
        let commits = commit_ids(&repo, &revs).await?;
        let head = assert_cherries(&repo, &commits, "move", true, &inv.cancel).await?;
        Ok((commits, head))
    })
    .await?;
    let prompt = format!("Create branch from {}: ", cherries(commits.len()));
    let branch = read_text(&core, &inv, &prompt, "", None).await?;
    let branch = branch.trim();
    if branch.is_empty() || names.local.iter().any(|b| b == branch) {
        return Err(CmdError::user("Give the name of a new branch"));
    }
    let mut ctx = menus::MenuContext::default();
    menus::read_repository(&repo, &mut ctx, false).await?;
    let fallback = commits.first().map(|c| format!("{c}^"));
    let default = ctx.upstream_branch().or(fallback);
    let start = choose_ref(
        &core,
        &inv,
        &format!("Create {branch} starting at"),
        &names.all(),
        default.as_deref(),
        RefInput::Revision,
    )
    .await?;
    cherry_move(
        &core,
        &inv,
        &repo,
        Move {
            args,
            commits: &commits,
            src: Some(&current),
            checked: Some(&head),
            on: &current,
            head: &head,
            dst: branch,
            start: Some(&start),
            stay_on_dst: stay,
        },
    )
    .await
}

async fn no_commit(repo: &RepoHandle) -> Result<Option<menus::RepoConfig>, CmdError> {
    let opts = repo.paths().git_dir.join("sequencer/opts");
    let opts = crate::suffixes::git_path(&repo.paths().worktree, &opts)?;
    let read = [
        "config".into(),
        "-z".into(),
        "--file".into(),
        opts,
        "--get-regexp".into(),
        "^options[.]".into(),
    ];
    let out = repo
        .run(GitInvocation::read(read), CancelToken::detached())
        .await
        .map_err(crate::sections::git_error)?;
    // No matching key (including a missing opts file) is a silent exit 1.
    if out.code() == Some(1) && out.stdout.is_empty() && out.stderr.is_empty() {
        return Ok(None);
    }
    let config = menus::RepoConfig::parse(
        &out.complete_stdout("config")
            .map_err(crate::sections::git_error)?,
    );
    Ok(config
        .get("options.no-commit")
        .is_some_and(menus::git_true)
        .then_some(config))
}

/// A single `git revert -n` can leave REVERT_HEAD but no todo or options.
pub(crate) async fn apply_options(
    repo: &RepoHandle,
    sequence: &Sequence,
) -> Result<Option<menus::RepoConfig>, CmdError> {
    if !sequence.todo.is_empty() {
        return no_commit(repo).await;
    }
    if sequence.kind == SequenceKind::Revert
        && let [oid] = sequence.heads.as_slice()
        && applied_revert(repo, oid).await?
    {
        return Ok(Some(menus::RepoConfig::default()));
    }
    Ok(None)
}

async fn applied_revert(repo: &RepoHandle, oid: &str) -> Result<bool, CmdError> {
    let conflicts = safety::conflict_paths(repo).await?;
    if conflicts.is_empty() {
        return Ok(true);
    }
    // A normal revert also leaves REVERT_HEAD at a conflict. Look only at
    // Git's automatic result, never at fixes staged after that stop.
    let Some(tree) = safety::object_with_cancel(repo, "AUTO_MERGE^{tree}", &CancelToken::detached()).await?
    else {
        return Ok(false);
    };
    let automatic = changed_paths(repo, &["HEAD", &tree]).await?;
    if automatic.is_subset(&conflicts) {
        return Ok(false);
    }
    // Where HEAD matched the reverted commit, an ordinary revert would have
    // restored the parent's version. Extra content came from the starting index.
    menus::check_rev(oid)?;
    let parents = read_git(repo, &["rev-parse", &format!("{oid}^@")]).await?;
    let parent = parents.trim();
    if !is_full_oid(parent) {
        // A single external revert records no mainline choice for a merge.
        return Ok(false);
    }
    let diverged = changed_paths(repo, &["HEAD", oid]).await?;
    let extra = changed_paths(repo, &[parent, &tree]).await?;
    Ok(automatic
        .difference(&conflicts)
        .any(|p| !diverged.contains(p) && extra.contains(p)))
}

async fn sequencer_continue(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let (command, sequence) = sequencing(&repo).await?;
    if let Some(options) = checking(&core, &inv, apply_options(&repo, &sequence)).await? {
        return apply::resume(&core, &inv, &repo, command, sequence, options, None).await;
    }
    if crate::stash::has_conflicts(&repo).await? {
        return Err(CmdError::user("Cannot continue due to unresolved conflicts"));
    }
    let plan = Plan::new("nothing was committed").resume(&core, sequence)?;
    run_editing(&core, &repo, &[command.to_owned(), "--continue".to_owned()], plan)
        .await
        .map_err(|e| e.error)
}

async fn sequencer_skip(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let (command, sequence) = sequencing(&repo).await?;
    if let Some(step) = checking(
        &core,
        &inv,
        apply::saved_step(&*core.services().vfs, &repo, &sequence),
    )
    .await?
    {
        let options = checking(&core, &inv, apply_options(&repo, &sequence))
            .await?
            .ok_or_else(|| CmdError::user("Missing no-commit options for the stopped step"))?;
        return apply::resume(&core, &inv, &repo, command, sequence, options, Some(step)).await;
    }
    let plan = Plan::new("nothing was skipped")
        .discard_step(&core, &inv, &repo, sequence, Discard::Skip)
        .await?;
    run_editing(&core, &repo, &[command.to_owned(), "--skip".to_owned()], plan)
        .await
        .map_err(|e| e.error)?;
    finish_picks(&core, &repo, command).await
}

async fn sequencer_abort(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let (command, sequence) = sequencing(&repo).await?;
    let plan = Plan::new("nothing was aborted")
        .discard_step(&core, &inv, &repo, sequence, Discard::AbortSequence { command })
        .await?;
    let done = run_git_if(&core, &repo, SEQUENCE, &[command, "--abort"], plan).await?;
    // If HEAD moved, Git clears the sequencer and exits successfully without rewinding.
    let warning = String::from_utf8_lossy(&done.output.stderr);
    if !warning.trim().is_empty() {
        core.update(|cx| cx.editor().message_literal(warning.trim()))?;
    }
    Ok(())
}

async fn revert_and_commit(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    pick(&core, &inv, &["revert"], REVERT_MENU, "Revert commit").await
}

async fn revert_no_commit(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    pick(
        &core,
        &inv,
        &["revert", "--no-commit"],
        REVERT_MENU,
        "Revert changes",
    )
    .await
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reset {
    Mixed,
    Soft,
    Hard,
    Keep,
    Index,
    Worktree,
}

fn reset_argv(how: Reset, to: &str) -> Vec<String> {
    let argv: Vec<&str> = match how {
        Reset::Mixed => vec!["reset", "--mixed", to, "--"],
        Reset::Soft => vec!["reset", "--soft", to, "--"],
        Reset::Hard => vec!["reset", "--hard", to, "--"],
        Reset::Keep => vec!["reset", "--keep", to, "--"],
        // A pathspec limits reset to the index so HEAD stays put.
        Reset::Index => vec!["reset", to, "--", "."],
        Reset::Worktree => vec!["restore", "--source", to, "--worktree", "--", "."],
    };
    argv.into_iter().map(str::to_owned).collect()
}

/// A reset that moves HEAD must still find the branch and commit seen before the prompt.
async fn reset(core: AsyncCx, inv: Invocation, how: Reset) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let names = ref_names(&repo).await?;
    let head = Head::read(&repo).await?;
    let name = head.name();
    let prompt = match how {
        Reset::Mixed => format!("Reset {name} to"),
        Reset::Soft => format!("Soft reset {name} to"),
        Reset::Hard => format!("Hard reset {name} to"),
        Reset::Keep => format!("Reset {name} to"),
        Reset::Index => "Reset index to".to_owned(),
        Reset::Worktree => "Reset worktree to".to_owned(),
    };
    let to = choose_ref(&core, &inv, &prompt, &names.all(), None, RefInput::Revision).await?;
    let loss = match how {
        Reset::Hard => Some(Loss::Hard),
        Reset::Keep => Some(Loss::Keep),
        Reset::Worktree => Some(Loss::Worktree),
        Reset::Mixed | Reset::Soft | Reset::Index => None,
    };
    let (commit, plan) = match loss {
        Some(loss) => safety::confirm_reset(&core, &inv, &repo, loss, &head, &to).await?,
        // Before the first commit, `HEAD` stands for no files.
        None if how == Reset::Index && to == "HEAD" && head.commit.is_none() => {
            (to.clone(), Plan::new("nothing was reset").head(&head))
        }
        None => {
            let commit = safety::chosen_commit(&repo, &to).await?;
            let plan = Plan::new("nothing was reset").names(&to, Some(&commit));
            let plan = if how == Reset::Index {
                plan
            } else {
                plan.head(&head)
            };
            (commit, plan)
        }
    };
    let plan = if matches!(how, Reset::Index | Reset::Mixed | Reset::Keep) {
        let (plan, changes) = plan.index_changes(&core, &repo, safety::IndexUse::Reset).await?;
        safety::protect_partial(&core, &repo, plan, &changes, true).await?
    } else {
        plan
    };
    if matches!(how, Reset::Mixed | Reset::Soft | Reset::Keep) {
        save_undone_message(&core, &repo, &commit).await?;
    }
    let classes = Classes::INDEX | Classes::WORKTREE | Classes::REFS;
    crate::option_readers::remember_targets(&core, &repo, std::slice::from_ref(&to), &inv.cancel).await?;
    run_git_if(&core, &repo, classes, &reset_argv(how, &commit), plan)
        .await
        .map(drop)
}

async fn reset_quickly(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    reset(core, inv, Reset::Mixed).await
}

/// Resetting to `HEAD~` undoes the last commit, so keep its message for reuse.
async fn save_undone_message(core: &AsyncCx, repo: &RepoHandle, to: &str) -> CmdResult {
    let to = read_git(repo, &["rev-parse", "--verify", "--quiet", to])
        .await
        .unwrap_or_default();
    let parent = read_git(repo, &["rev-parse", "--verify", "--quiet", "HEAD~"])
        .await
        .unwrap_or_default();
    if to.trim().is_empty() || to.trim() != parent.trim() {
        return Ok(());
    }
    let message = read_git(repo, &["show", "-s", "--format=%B", "HEAD"]).await?;
    core.update(|cx| message_mode::save_message(cx.editor(), &message))?;
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let commands: [(&str, &str, AsyncRun); 21] = [
        (
            CHERRY_MENU,
            "Show the cherry-pick menu: pick, apply, harvest, donate and spin commits off.",
            |c, i, _| Box::pin(async move { menus::open(&c, &i, CHERRY_MENU).await }),
        ),
        (
            REVERT_MENU,
            "Show the revert menu: revert commits, with or without committing.",
            |c, i, _| Box::pin(async move { menus::open(&c, &i, REVERT_MENU).await }),
        ),
        (
            RESET_MENU,
            "Show the reset menu: reset HEAD, the index or the work tree.",
            |c, i, _| Box::pin(async move { menus::open(&c, &i, RESET_MENU).await }),
        ),
        (
            "git.cherry_copy",
            "Cherry-pick commits onto HEAD. The revision defaults to the ref or commit at point.",
            |c, i, a| Box::pin(cherry_copy(c, i, a)),
        ),
        (
            "git.cherry_apply",
            "Apply commits' changes without committing them. The revision defaults to the ref or commit at point.",
            |c, i, a| Box::pin(cherry_apply(c, i, a)),
        ),
        (
            "git.cherry_harvest",
            "Move commits from another branch onto the current one. The revision defaults to the ref or \
             commit at point.",
            |c, i, a| Box::pin(cherry_harvest(c, i, a)),
        ),
        (
            "git.cherry_donate",
            "Move commits of the current branch onto another branch. The revision defaults to the ref or \
             commit at point.",
            |c, i, a| Box::pin(cherry_donate(c, i, a)),
        ),
        (
            "git.cherry_spinout",
            "Move commits of the current branch onto a new branch. The revision defaults to the ref or commit \
             at point.",
            |c, i, _| Box::pin(cherry_spin(c, i, false)),
        ),
        (
            "git.cherry_spinoff",
            "Move commits of the current branch onto a new branch and check it out. The revision defaults to \
             the ref or commit at point.",
            |c, i, _| Box::pin(cherry_spin(c, i, true)),
        ),
        (
            "git.sequencer_continue",
            "Go on with the cherry-pick or revert in progress.",
            |c, i, a| Box::pin(sequencer_continue(c, i, a)),
        ),
        (
            "git.sequencer_skip",
            "Skip the commit the cherry-pick or revert stopped at.",
            |c, i, a| Box::pin(sequencer_skip(c, i, a)),
        ),
        (
            "git.sequencer_abort",
            "Abort the cherry-pick or revert in progress.",
            |c, i, a| Box::pin(sequencer_abort(c, i, a)),
        ),
        (
            "git.revert_and_commit",
            "Revert commits, committing each. The revision defaults to the ref or commit at point.",
            |c, i, a| Box::pin(revert_and_commit(c, i, a)),
        ),
        (
            "git.revert_no_commit",
            "Revert commits' changes without committing. The revision defaults to the ref or commit at point.",
            |c, i, a| Box::pin(revert_no_commit(c, i, a)),
        ),
        (
            "git.reset_mixed",
            "Reset HEAD and the index to a commit. The revision defaults to the ref or commit at point.",
            |c, i, _| Box::pin(reset(c, i, Reset::Mixed)),
        ),
        (
            "git.reset_soft",
            "Reset HEAD to a commit. The revision defaults to the ref or commit at point.",
            |c, i, _| Box::pin(reset(c, i, Reset::Soft)),
        ),
        (
            "git.reset_hard",
            "Reset HEAD, the index and the work tree to a commit. Ask before discarding uncommitted \
             changes or overwriting untracked files, including ignored files. The revision defaults to \
             the ref or commit at point.",
            |c, i, _| Box::pin(reset(c, i, Reset::Hard)),
        ),
        (
            "git.reset_keep",
            "Reset HEAD and the index to a commit and update the work tree, keeping local changes where \
             Git can. Git refuses conflicting changes. The revision defaults to the ref or commit at point.",
            |c, i, _| Box::pin(reset(c, i, Reset::Keep)),
        ),
        (
            "git.reset_index",
            "Reset the index to a commit. The revision defaults to the ref or commit at point.",
            |c, i, _| Box::pin(reset(c, i, Reset::Index)),
        ),
        (
            "git.reset_worktree",
            "Restore the work tree from a commit, leaving HEAD and the index unchanged. Ask before \
             discarding unstaged changes or overwriting untracked files. The revision defaults to the \
             ref or commit at point.",
            |c, i, _| Box::pin(reset(c, i, Reset::Worktree)),
        ),
        (
            "git.reset_quickly",
            "Reset HEAD and the index to a commit, the one at point by default.",
            |c, i, a| Box::pin(reset_quickly(c, i, a)),
        ),
    ];
    for (name, doc, run) in commands {
        reg.command(CommandDef::anywhere(name, doc, Handler::Async(run)))?;
    }
    Ok(())
}
