// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Commit and file commands share menus loaded on demand from `runtime/lua/ned/git/commit.lua`.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::future::join;
use ned_base::{BufferId, CallerId, CancelToken};
use ned_core::command::{ArgSpec, ArgValue, Args};
use ned_core::edit_session::{self, EditEnd, Placement};
use ned_core::files::{save, sync, visit::moves::MoveVisits};
use ned_core::keymap::map::{Predicate, define_predicate};
use ned_core::menu;
use ned_core::prompt::{Asker, ask};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::waits::EntryGuard;
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Cx, Editor, Handler, Invocation, OwnerClass};
use ned_git::cli::Invocation as GitInvocation;
use ned_git::parse::diff::FileStatus;
use ned_git::parse::quoted_path::RepoPath;
use ned_git::parse::sequencer::SequenceKind;
use ned_git::parse::status_v2::Change;
use ned_git::repo::EditorWait;
use ned_git::repo::class::Classes;
use ned_git::{Editor as GitEditor, RepoHandle, Scopes, WriteOp};
use ned_lua::unit::{self, UnitOptions, UnitOutcome};
use ned_platform::fs::{FileKind, Stat, if_present};

use crate::AsyncRun;
use crate::diff_buffer;
use crate::gutter_ui;
use crate::log;
use crate::menus::{self, confirm};
use crate::process_buffer::{self, GitRun};
use crate::rebase;
use crate::revision;
use crate::safety::{self, Changes, Head, Plan};
use crate::sections;

pub const COMMIT_MENU: &str = "git.commit";

pub const FILE_MENU: &str = "git.file_dispatch";

const MENUS_FILE: &str = "ned/git/commit.lua";

pub fn ensure_menus(core: &AsyncCx) -> CmdResult {
    if core.read(|r| menu::engine::spec(r.editor(), COMMIT_MENU).is_some())? {
        return Ok(());
    }
    let opts = UnitOptions {
        class: OwnerClass::Base,
        ..UnitOptions::reload()
    };
    let report = unit::run_embedded(core, "git menus", MENUS_FILE, &opts);
    match report.outcome {
        UnitOutcome::Ok => menus::define_ahead(core, crate::repository::shortlog::MENU),
        UnitOutcome::Failed { message, .. } => Err(CmdError::user(format!("The git menus: {message}"))),
        other => Err(CmdError::user(format!("The git menus: {other:?}"))),
    }
}

pub(crate) async fn open_menu(core: AsyncCx, name: &'static str) -> CmdResult {
    ensure_menus(&core)?;
    core.update(|cx| menu::open(cx, name))?
}

pub(crate) async fn open_menu_with(core: AsyncCx, name: &'static str, args: Vec<Arc<str>>) -> CmdResult {
    ensure_menus(&core)?;
    if core.read(|r| menu::engine::has_override(r, name))? {
        return core.update(|cx| menu::open(cx, name))?;
    }
    core.update(|cx| {
        menu::open(cx, name)?;
        give_args(cx, &args, None)
    })?
}

/// An open menu normally keeps its initial layout, so new values need a layout pass.
pub(crate) fn give_args(
    cx: &mut Cx<'_>,
    args: &[Arc<str>],
    arranged: Option<menu::Arrangement>,
) -> CmdResult {
    let Some(open) = menu::top(cx.editor()).cloned() else {
        return Ok(());
    };
    menu::quietly(cx, |cx| {
        for (i, switch) in open.spec.switches.iter().enumerate() {
            // Applying an earlier switch may already have cleared its opposite.
            if let Some(live) = menu::top(cx.editor())
                && !open.edited(&switch.id)
                && switch.detail != 0
                && switch.is_on(args) != switch.is_on(&live.args)
            {
                let live = live.clone();
                menu::engine::set_switch(cx, &live, i, switch.is_on(args))?;
            }
        }
        for (i, option) in open.spec.options.iter().enumerate() {
            // An option can occur several times, as in `--author=A --author=B`.
            let wanted = option.values(args);
            if let Some(live) = menu::top(cx.editor())
                && !open.edited(&option.id)
                && option.detail != 0
                && wanted != option.values(&live.args)
            {
                menu::engine::set_option_values(cx, i, &wanted)?;
            }
        }
        CmdResult::Ok(())
    })?;
    menu::engine::arrange_as(cx, arranged);
    Ok(())
}

/// Only a command invoked from this menu inherits its live arguments.
/// `None` leaves the command to supply the menu's default.
pub(crate) fn menu_value(
    core: &AsyncCx,
    inv: &Invocation,
    name: &str,
) -> Result<Option<Vec<Arc<str>>>, CmdError> {
    if let Some(call) = menus::git_call(inv) {
        return Ok((&*call.name == name).then(|| call.args.clone()));
    }
    menu_default(core, name, Some(inv))
}

/// Saved arguments need the Lua menu definition for validation. Otherwise defer loading it.
pub(crate) fn menu_default(
    core: &AsyncCx,
    name: &str,
    inv: Option<&Invocation>,
) -> Result<Option<Vec<Arc<str>>>, CmdError> {
    let unchecked = core.read(|r| {
        menu::engine::spec(r.editor(), name).is_none()
            && menu::history::saved(&r.services().store, name).is_some()
    })?;
    if unchecked {
        // This also resolves generated menus such as Log refresh outside commit.lua.
        menus::define_ahead(core, name)?;
    }
    core.update(|cx| {
        let Some(spec) = menu::engine::spec(cx.editor(), name) else {
            if unchecked {
                return Err(CmdError::user(format!("Cannot check saved settings for {name}")));
            }
            return Ok(None);
        };
        match inv {
            Some(inv) => menus::saved_args(cx, inv, &spec).map(Some),
            None => Ok(Some(menu::engine::visible_args(
                &spec,
                &menu::engine::command_value_of(cx, &spec),
            ))),
        }
    })?
}

pub(crate) fn menu_args(core: &AsyncCx, inv: &Invocation) -> Result<Vec<String>, CmdError> {
    Ok(menu_value(core, inv, COMMIT_MENU)?
        .unwrap_or_default()
        .iter()
        .map(ToString::to_string)
        .collect())
}

pub(crate) enum EditMode {
    /// The helper sends its own edit request.
    Helper,
    Once,
    Sequence,
    /// The write precondition pins HEAD. Git supplies the prepared tree when it opens the editor.
    Commit {
        head: Option<String>,
        amend: bool,
    },
}

async fn commit(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    args: Vec<String>,
    plan: Plan,
    changes: &Changes,
) -> CmdResult {
    let all = args.iter().any(|arg| arg == "--all");
    if all {
        let conflicts = safety::unmerged_in_status(changes);
        if let Some(question) = safety::stage_question(repo, &conflicts, true).await? {
            gutter_ui::confirm(core, inv, question, "Abort").await?;
        }
    }
    let plan = safety::protect_partial(core, repo, plan, changes, all).await?;
    // `ned-edit` needs a local Git process and a running API server.
    let helper = core.read(|r| rebase::editor_env(r.editor(), repo))?;
    let amend = args.iter().any(|arg| arg == "--amend");
    let operation = if amend { "amend" } else { "new" };
    let mode = if helper.is_some() {
        EditMode::Helper
    } else {
        EditMode::Commit {
            head: changes.0.commit.clone(),
            amend,
        }
    };
    let editor = helper.map_or(GitEditor::Sleeping, GitEditor::Command);
    // Git verifies the old tip itself, but two branches can point at the same commit.
    let branch = ned_core::shell::ShellKind::Posix.quote(changes.0.branch.as_deref().unwrap_or_default());
    let command = editor.git_editor();
    let command = command.to_string_lossy();
    let editor = GitEditor::Command(
        format!(
            "ned_commit() {{ export NED_GIT_COMMIT={operation}; {command} \"$@\" && branch=$(git branch --show-current) && \
             {{ test \"$branch\" = {branch} || {{ echo 'Branch changed while editing' >&2; return 1; }}; }}; \
             }}; ned_commit"
        )
        .into(),
    );
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (op, wait) = WriteOp::commit(&args, editor);
    let op = op.only_if(plan.still(repo));
    // Deliver queued status commands before the message buffer can take focus.
    let _input = core.open_lane();
    run_edited(core, repo, op, wait, mode).await.map_err(|e| e.error)
}

pub(crate) fn message_editor(ed: &Editor, repo: &RepoHandle) -> (GitEditor, EditMode) {
    match rebase::editor_env(ed, repo) {
        Some(command) => (GitEditor::Command(command), EditMode::Helper),
        None => (GitEditor::Sleeping, EditMode::Once),
    }
}

/// With the sleeping editor, ned owns the edit session and keeps its buffer as a draft.
pub(crate) async fn run_edited(
    core: &AsyncCx,
    repo: &RepoHandle,
    op: WriteOp,
    wait: EditorWait,
    mode: EditMode,
) -> Result<(), process_buffer::RunError> {
    let ended = CancelToken::detached();
    let git = async {
        let outcome = process_buffer::run_with_cause(core, repo, GitRun::Write(op)).await;
        ended.cancel();
        outcome
    };
    let serve = async {
        let mut session = wait.opened().await?;
        if matches!(mode, EditMode::Helper) {
            // Keep the command alive until Git exits. `ned-edit` ends its own session.
            return Some(session);
        }
        let mut commit = match &mode {
            EditMode::Commit { head, amend } => {
                session.index_tree.take().map(|tree| edit_session::GitCommit {
                    tree,
                    head: head.clone(),
                    amend: Some(*amend),
                })
            }
            _ => None,
        };
        loop {
            let target = edit_session::EditTarget {
                path: session.file().to_path_buf(),
                commit: commit.take(),
            };
            let edited = edit_session::wait_at(
                core,
                target,
                CallerId::default(),
                None,
                Placement::Selected,
                &ended,
            )
            .await;
            match edited {
                Ok(EditEnd::Finished) if matches!(mode, EditMode::Sequence) => {
                    if session.accept_and_wait().await.ok()? {
                        continue;
                    }
                }
                Ok(end) => {
                    let _ = session.finish(end == EditEnd::Finished);
                }
                // Wait for the core to close the session so Git's final message stays visible.
                Err(_) if ended.is_cancelled() => {
                    let _ = core.services().core.call("git-edit-session", |_| ()).await;
                }
                Err(err) => {
                    let _ = session.fail(&err.to_string());
                }
            }
            return None;
        }
    };
    let (outcome, _session) = join(git, serve).await;
    outcome.map(drop)
}

async fn commit_menu(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    if commit_repository(&core, &inv).await?.is_none() {
        return Ok(());
    }
    open_menu(core, COMMIT_MENU).await
}

fn message_dir(ed: &Editor, b: BufferId) -> Option<&Path> {
    let file = ed.buffers.get(b)?.file.as_ref()?;
    if file.path.file_name()? != "COMMIT_EDITMSG" {
        return None;
    }
    edit_session::session_of(ed, b)?;
    file.path.parent()
}

/// A repeat in the message itself needs no repository discovery. The user
/// can finish the session while discovery in the Git directory is pending.
async fn commit_repository(core: &AsyncCx, inv: &Invocation) -> Result<Option<RepoHandle>, CmdError> {
    if core.read(|r| message_dir(r.editor(), inv.buffer).is_some())? {
        return Ok(None);
    }
    let repo = menus::current_repository(core, inv).await?;
    let editing = core.read(|r| {
        let ed = r.editor();
        ed.buffers
            .iter()
            .find_map(|(b, _)| (message_dir(ed, b) == Some(repo.paths().git_dir.as_path())).then_some(b))
    })?;
    if let Some(b) = editing {
        core.update(|cx| ned_core::list::target::show(cx, b, ned_core::list::index::Visit::Here))??;
        return Ok(None);
    }
    Ok(Some(repo))
}

/// Even a commit without an editor writes COMMIT_EDITMSG. Claim it before the
/// first status read and keep it until Git has finished reading the message.
pub(crate) async fn begin_commit(
    core: &AsyncCx,
    inv: &Invocation,
) -> Result<Option<(RepoHandle, EntryGuard)>, CmdError> {
    let Some(repo) = commit_repository(core, inv).await? else {
        return Ok(None);
    };
    let message = repo.paths().git_dir.join("COMMIT_EDITMSG");
    let origin = core.update(|cx| {
        process_buffer::require_idle(cx.editor(), inv.buffer)?;
        edit_session::expect_file(cx, message, inv)
            .ok_or_else(|| CmdError::user("A commit is already in progress"))
    })??;
    Ok(Some((repo, origin)))
}

/// A merge resolution may equal `HEAD` and leave nothing staged.
async fn create(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let Some((repo, _origin)) = begin_commit(&core, &inv).await? else {
        return Ok(());
    };
    let mut args = menu_args(&core, &inv)?;
    let guard = Plan::new("nothing was committed");
    let (plan, changes) =
        safety::checking(&core, &inv, guard.commit_changes(&core, &repo, &args, true)).await?;
    let staged = changes.1.iter().any(|(e, _)| safety::staged(e));
    if !staged
        && !args.iter().any(|a| a == "--all" || a == "--allow-empty")
        && rebase::sequence_kind(&repo).await? != Some(SequenceKind::Merge)
    {
        if !changes
            .1
            .iter()
            .any(|(e, _)| matches!(e.change, Change::Tracked { .. }))
        {
            return Err(CmdError::user("Nothing staged (or unstaged)"));
        }
        let question = "Nothing staged.  Commit all changes to tracked files?";
        if !confirm(&core, &inv, question).await? {
            return Err(CmdError::user("Abort"));
        }
        args.push("--all".to_owned());
    }
    commit(&core, &inv, &repo, args, plan, &changes).await
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    Leading(&'static [&'static str]),
    /// The flag selects whether to edit the message.
    Targeted(&'static str, bool),
    Instant(&'static str),
}

const CREATE: Shape = Shape::Leading(&[]);

const SHAPES: [(&str, Shape); 11] = [
    ("git.commit_create", CREATE),
    ("git.commit_extend", Shape::Leading(&["--amend", "--no-edit"])),
    ("git.commit_amend", Shape::Leading(&["--amend"])),
    (
        "git.commit_reword",
        Shape::Leading(&["--amend", "--only", "--allow-empty"]),
    ),
    ("git.commit_fixup", Shape::Targeted("--fixup=", false)),
    ("git.commit_squash", Shape::Targeted("--squash=", false)),
    ("git.commit_alter", Shape::Targeted("--fixup=amend:", true)),
    ("git.commit_augment", Shape::Targeted("--squash=", true)),
    ("git.commit_revise", Shape::Targeted("--fixup=reword:", true)),
    ("git.commit_instant_fixup", Shape::Instant("--fixup=")),
    ("git.commit_instant_squash", Shape::Instant("--squash=")),
];

impl Shape {
    fn of(name: &str, menu: &[String]) -> Option<Self> {
        let &(_, shape) = SHAPES.iter().find(|(n, _)| *n == name)?;
        // A plain fixup discards its message. Copy just the target's message, with its new trailer.
        Some(match shape {
            Shape::Instant("--fixup=") if menu.iter().any(|a| a == "--signoff") => {
                Shape::Instant("--fixup=amend:")
            }
            _ => shape,
        })
    }

    fn targets(self) -> bool {
        !matches!(self, Shape::Leading(_))
    }

    fn commit_args(self, rev: &str, menu: &[String], replay_editor: bool) -> Vec<String> {
        let reedit = menu.iter().any(|a| a.starts_with("--reedit-message="));
        match self {
            Shape::Leading(first) => with_args(first, menu),
            Shape::Targeted(option, edit) => targeted_args(option, rev, edit || reedit, menu),
            // With ned-edit, squash opens the combined message during replay.
            Shape::Instant(option) => instant_args(option, rev, reedit && !replay_editor, menu),
        }
    }

    /// `from` is the target's parent or `--root`.
    fn then(self, from: &str, menu: &[String]) -> Option<Vec<String>> {
        matches!(self, Shape::Instant(_)).then(|| {
            let replay = menu
                .iter()
                .map(String::as_str)
                .filter(|a| *a == "--no-verify" || a.starts_with("--gpg-sign="));
            ["rebase", "-i", "--no-autosquash", "--autostash", "--keep-empty"]
                .into_iter()
                .chain(replay)
                .chain([from])
                .map(str::to_owned)
                .collect()
        })
    }
}

/// Check the rebase range before creating an instant fixup or squash commit.
async fn shaped(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let name = core.read(|r| {
        let ed = r.editor();
        ed.reg.commands.get(inv.command).map(|c| Arc::clone(&c.name))
    })?;
    // Read now: another menu may run a command while the target is picked in a log.
    let menu = menu_args(&core, &inv)?;
    let shape = name
        .as_deref()
        .and_then(|name| Shape::of(name, &menu))
        .ok_or_else(|| CmdError::user("Not a commit command"))?;
    if shape.targets() {
        log::will_select(&core, &inv)?;
    }
    let shown = core.read(|r| {
        let b = r.editor().buffers.get(inv.buffer)?;
        sections::SectionData::snapshot(b.ext.get::<ned_core::section::SectionState>()?.data()?)
    })?;
    let Some((repo, origin)) = begin_commit(&core, &inv).await? else {
        return Ok(());
    };
    let guard = if shape.targets() {
        Plan::rewrite(&core, &inv, &repo, "nothing was committed").await?
    } else {
        Plan::new("nothing was committed")
    };
    let replay_editor = core.read(|r| rebase::editor_env(r.editor(), &repo))?;
    let args = shape.commit_args("", &menu, replay_editor.is_some());
    let (plan, changes) =
        safety::checking(&core, &inv, guard.commit_changes(&core, &repo, &args, false)).await?;
    let shown = shown.filter(|_| args.iter().any(|a| a == "--no-edit"));
    if let Some(s) = shown
        .as_ref()
        .filter(|s| s.answered.intersects(Scopes::HEAD | Scopes::STAGED))
    {
        let head = &changes.0;
        // The header and the staged rows can refresh separately.
        let stale = s.refs.head.as_ref().is_some_and(|header| {
            Some(&header.oid) != head.commit.as_ref()
                || head.branch.as_ref().is_some_and(|b| b != &header.name)
        });
        if stale || s.head.branch != head.branch || s.head.oid != head.commit {
            return Err(CmdError::user("HEAD has changed since it was shown"));
        }
    }
    if let Some(shown) = shown.filter(|s| s.answered.contains(Scopes::STAGED)) {
        let mut paths = safety::staged_paths(&changes);
        paths.extend(shown.staged.files.iter().map(|f| f.path.clone()));
        let entries = safety::index_entries(&repo, &paths).await?;
        if crate::apply::shown_index(&shown, &paths).as_ref() != Some(&entries) {
            return Err(CmdError::user("The index has changed since it was shown"));
        }
    }
    if !shape.targets() {
        return commit(&core, &inv, &repo, args, plan, &changes).await;
    }
    let target = if changes.0.commit.is_none() {
        // An unborn branch has no log, but a fixup may still name another branch's commit.
        if matches!(shape, Shape::Instant(_)) {
            plan.tip()?;
        }
        revision::read_rev(&core, &inv, &repo, "Target commit: ", None)
            .await?
            .to_string()
    } else {
        log::read_commit(&core, &inv, &repo, "Target commit").await?
    };
    let rev = safety::chosen_commit(&repo, &target).await?;
    let mut then = None;
    if let Shape::Instant(option) = shape {
        rebase::assert_ancestor(&repo, &rev, plan.tip()?).await?;
        rebase::refuse_merge(&repo, &rev).await?;
        safety::confirm_instant(&core, &inv, &repo, &plan, &rev, option == "--squash=").await?;
        let from = rebase::confirm_merges(&core, &inv, &repo, plan.tip()?, &rev, &[]).await?;
        then = shape.then(&from, &menu).map(|argv| (argv, from));
    }
    crate::option_readers::remember_targets(&core, &repo, std::slice::from_ref(&rev), &inv.cancel).await?;
    let first = plan.clone().names(&target, Some(&rev));
    let args = shape.commit_args(&rev, &menu, replay_editor.is_some());
    commit(&core, &inv, &repo, args, first, &changes).await?;
    drop(origin);
    let Some((argv, from)) = then else { return Ok(()) };
    let next = plan
        .after_commit(&repo, "the commit was made but nothing was rebased")
        .await?;
    let action = match shape {
        Shape::Instant("--squash=") => "squash",
        Shape::Instant("--fixup=amend:") => "fixup -C",
        _ => "fixup",
    };
    let next = rebase::replay(&core, &repo, next, &from, &from).await?;
    let editor = rebase::fold_editor(&rev, next.tip()?, action);
    let mut replay = GitInvocation::new(rebase::REBASE | Classes::EDITOR, argv);
    if matches!(shape, Shape::Instant("--fixup=amend:")) {
        // The sequencer runs commit again when it folds the signed-off message.
        replay = replay
            .global("-c".into())
            .global("commit.cleanup=verbatim".into());
    }
    rebase::run_with_editors(&core, &repo, replay, &editor, replay_editor, next)
        .await
        .map_err(|e| e.error)
}

fn with_args(first: &[&str], menu: &[String]) -> Vec<String> {
    first
        .iter()
        .map(|s| (*s).to_owned())
        .chain(menu.iter().cloned())
        .collect()
}

fn targeted_args(option: &str, rev: &str, edit: bool, menu: &[String]) -> Vec<String> {
    let flag = if edit { "--edit" } else { "--no-edit" };
    with_args(&[&format!("{option}{rev}"), flag], menu)
}

fn instant_args(option: &str, rev: &str, edit: bool, menu: &[String]) -> Vec<String> {
    // Autosquash will fold this temporary commit into its target, so skip signing it.
    let mut args = targeted_args(option, rev, edit, menu);
    args.retain(|a| !a.starts_with("--gpg-sign="));
    args.insert(0, "--no-gpg-sign".to_owned());
    if option == "--fixup=amend:" {
        // fixup -C takes this copy of the original message, including any comment lines.
        args.push("--cleanup=verbatim".to_owned());
    }
    args
}

/// The preview omits `--all` when adding it requires confirmation.
pub(crate) fn preview(name: &str, menu: &[String], replay_editor: bool) -> Option<Vec<Vec<OsString>>> {
    let shape = Shape::of(name, menu)?;
    let rev = "<commit>";
    let commit = commit_argv(&shape.commit_args(rev, menu, replay_editor));
    let then = shape
        .then(&format!("{rev}^"), menu)
        .map(|args| args.into_iter().map(OsString::from).collect());
    Some(std::iter::once(commit).chain(then).collect())
}

fn commit_argv(args: &[String]) -> Vec<OsString> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    WriteOp::commit(&args, GitEditor::Sleeping)
        .0
        .invocation()
        .args()
        .to_vec()
}

async fn file_dispatch(core: AsyncCx, _inv: Invocation, _args: Args) -> CmdResult {
    open_menu(core, FILE_MENU).await
}

async fn visited(core: &AsyncCx, inv: &Invocation) -> Result<(RepoHandle, PathBuf, RepoPath), CmdError> {
    let repo = menus::repository(core, inv).await?;
    let path = diff_buffer::visited_file(core, inv)?;
    let relative = diff_buffer::repo_path(&repo, &path)?;
    Ok((repo, path, relative))
}

async fn file_operand(
    core: &AsyncCx,
    inv: &Invocation,
    prompt: &str,
) -> Result<(RepoHandle, PathBuf, RepoPath), CmdError> {
    core.read(|r| sections::require_current_rows(r.editor(), inv.buffer))??;
    let repo = menus::repository(core, inv).await?;
    if let Ok(path) = diff_buffer::visited_file(core, inv) {
        let file = crate::point::relative_path(&path, &repo.paths().worktree)
            .ok_or_else(|| CmdError::user("File is outside the repository"))?;
        return Ok((repo, path, file));
    }
    let file = crate::pickers::read_tracked_file(core, inv, &repo, prompt).await?;
    let path = file.under(&repo.paths().worktree);
    Ok((repo, path, file))
}

pub(crate) fn file_op(classes: Classes, args: &[&str], paths: Vec<RepoPath>) -> WriteOp {
    let argv = args
        .iter()
        .map(OsString::from)
        .chain(paths.iter().map(RepoPath::to_os_string));
    WriteOp::with_paths(GitInvocation::new(classes, argv), paths)
}

/// Capture both versions before asking. The write lane checks them again on every lock retry.
async fn visited_plan(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    file: &RepoPath,
    refused: &'static str,
) -> Result<(Plan, Vec<RepoPath>), CmdError> {
    let paths = std::slice::from_ref(file);
    let (files, entries) = safety::checking(core, inv, async {
        futures_util::try_join!(
            safety::Lost::visited(core, repo, file),
            safety::index_entries(repo, paths)
        )
    })
    .await?;
    let conflicts = safety::unmerged_in_index(&entries);
    Ok((Plan::new(refused).files(files).index(paths, entries), conflicts))
}

async fn file_stage(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let (repo, _, file) = visited(&core, &inv).await?;
    let paths = std::slice::from_ref(&file);
    let turn = process_buffer::index_turn(&core, &repo.paths().git_dir, paths, &inv.cancel).await?;
    let (plan, conflicts) = visited_plan(&core, &inv, &repo, &file, "check it and try again").await?;
    let (name, modified) = gutter_ui::name_and_modified(&core, inv.buffer)?;
    if modified {
        let question = format!("{name} has unsaved changes; stage the saved file? ");
        gutter_ui::confirm(&core, &inv, question, "Not staged").await?;
    }
    let ignored = !menus::read_git_bytes(
        &repo,
        &[
            OsStr::new("ls-files"),
            "--others".as_ref(),
            "--ignored".as_ref(),
            "--exclude-standard".as_ref(),
            "--".as_ref(),
            &file.to_os_string(),
        ],
    )
    .await?
    .is_empty();
    if ignored && !confirm(&core, &inv, "Visited file is ignored; stage anyway?").await? {
        return Err(CmdError::user("Abort"));
    }
    if let Some(question) = safety::stage_question(&repo, &conflicts, false).await? {
        gutter_ui::confirm(&core, &inv, question, "Not staged").await?;
    }
    let force = if ignored { "--force" } else { "--" };
    let mut args = vec!["add", force];
    if ignored {
        args.push("--");
    }
    let op = file_op(Classes::INDEX, &args, vec![file]).only_if(plan.still(&repo));
    process_buffer::run_with_turn(&core, &repo, GitRun::Write(op), Some(turn))
        .await
        .map(drop)
}

/// Before the first commit there is no `HEAD` to restore from.
async fn file_unstage(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let (repo, _, file) = visited(&core, &inv).await?;
    let path = file.to_os_string();
    let entries = safety::index_entries(&repo, std::slice::from_ref(&file)).await?;
    let head = safety::Head::read(&repo).await?;
    let mut plan = Plan::new("check it and try again").head(&head);
    if head.commit.is_none() {
        let vfs = Arc::clone(&core.services().vfs);
        let files = safety::stamps(&*vfs, &repo, vec![file.clone()]).await?;
        plan = plan.worktree(vfs, files);
    }
    // Include HEAD so a staged deletion still counts as tracked.
    let listed: &[&OsStr] = if head.commit.is_none() {
        &["ls-files".as_ref(), "--".as_ref(), &path]
    } else {
        &[
            "ls-files".as_ref(),
            "--with-tree=HEAD".as_ref(),
            "--".as_ref(),
            &path,
        ]
    };
    if menus::read_git_bytes(&repo, listed).await?.is_empty() {
        return Err(CmdError::user("Not visiting a tracked file"));
    }
    let staged = repo
        .live_rows(Scopes::STAGED, &inv.cancel)
        .await
        .map_err(sections::git_error)?;
    let before = match staged.staged.file(&file) {
        Some((_, diff)) if !diff.is_deferred() => {
            diff.orig.clone().filter(|_| diff.status == FileStatus::Renamed)
        }
        _ if staged.staged.truncated => diff_buffer::staged_rename_from(&repo, &file, &inv.cancel).await?,
        _ => None,
    };
    // The old name of a rename must still be absent from the index.
    let paths: Vec<_> = before.into_iter().chain([file]).collect();
    let plan = plan.index(&paths, entries);
    let op = WriteOp::unstage(&paths, head.commit.is_none()).only_if(plan.still(&repo));
    process_buffer::run(&core, &repo, GitRun::Write(op))
        .await
        .map(drop)
}

async fn file_untrack(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let (repo, _, file) = file_operand(&core, &inv, "Untrack file").await?;
    let op = file_op(Classes::INDEX, &["rm", "--cached", "--"], vec![file]);
    process_buffer::run(&core, &repo, GitRun::Write(op))
        .await
        .map(drop)
}

async fn file_delete(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let (repo, path, file) = visited(&core, &inv).await?;
    let (plan, _) = visited_plan(&core, &inv, &repo, &file, "nothing was deleted").await?;
    if !confirm(&core, &inv, &format!("Delete {file}?")).await? {
        return Err(CmdError::user("Abort"));
    }
    // An encoding change alone leaves the text version untouched.
    let clean = |ed: &mut Editor| {
        ed.flush(inv.buffer);
        ed.buffers
            .get(inv.buffer)
            .filter(|b| !b.unsaved_file())
            .map(|b| b.version())
    };
    let confirmed = core.update(|cx| clean(cx.editor()))?;
    let deleted = format!("Deleted {file}; its changed buffer stays open");
    let op =
        file_op(Classes::INDEX | Classes::WORKTREE, &["rm", "--"], vec![file]).only_if(plan.still(&repo));
    process_buffer::run(&core, &repo, GitRun::Write(op)).await?;
    core.update(|cx| {
        let ed = cx.editor();
        let unchanged = confirmed.is_some() && clean(ed) == confirmed;
        let visits = ed
            .buffers
            .get(inv.buffer)
            .and_then(|b| b.file.as_ref())
            .is_some_and(|f| f.path == path);
        match (visits, unchanged) {
            (true, true) => ed.kill_buffer(inv.buffer),
            (true, false) => ed.message_literal(deleted),
            (false, _) => {}
        }
    })?;
    Ok(())
}

async fn file_rename(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let (repo, path, file) = file_operand(&core, &inv, "Rename file").await?;
    if core.update(|cx| {
        let ed = cx.editor();
        ed.buffers.visiting(&path).is_some_and(|b| {
            ed.flush(b);
            ed.buffers.get(b).is_some_and(|buffer| buffer.modified())
        })
    })? {
        return Err(CmdError::user("Save the buffer before renaming its file"));
    }
    let spec = ArgSpec::Text {
        prompt: Arc::from(format!("Rename {} to file: ", file.label())),
        history: None,
        initial: ned_core::command::args::Initial::Text(Arc::from(file.label())),
    };
    let ArgValue::Text(new) = ask(&core, Asker::of(&inv), &spec, None).await? else {
        return Err(CmdError::user("No name"));
    };
    let operand = RepoPath::from_label(&new);
    if operand.as_bytes().is_empty() || operand == file {
        return Err(CmdError::user(format!("{file} keeps its name")));
    }
    let vfs = &core.services().vfs;
    let is_dir = async |path: &Path, kind: FileKind| match kind {
        FileKind::Symlink => ned_core::files::visit::is_directory(&core, path, &inv.cancel).await,
        _ => Ok(kind == FileKind::Dir),
    };
    let mut stamps = safety::stamps(&**vfs, &repo, vec![file.clone(), operand.clone()]).await?;
    let mut renamed = operand.under(&repo.paths().worktree);
    // Git appends the basename itself. Guard the resulting child as well as the operand.
    let new = if let Some(stat) = &stamps[&operand]
        && is_dir(&renamed, stat.kind).await?
    {
        renamed.push(path.file_name().ok_or_else(|| CmdError::user("No name"))?);
        let child = diff_buffer::repo_path(&repo, &renamed)?;
        if child == file {
            return Err(CmdError::user(format!("{file} keeps its name")));
        }
        stamps.extend(safety::stamps(&**vfs, &repo, vec![child.clone()]).await?);
        if let Some(stat) = &stamps[&child]
            && is_dir(&renamed, stat.kind).await?
        {
            return Err(CmdError::user(format!("{} is a directory", child.label())));
        }
        child
    } else {
        operand.clone()
    };
    let source = stamps[&file].clone().ok_or_else(|| safety::file_changed(&file))?;
    let plan = Plan::new("check it and try again").worktree(Arc::clone(vfs), stamps);
    let mv = GitInvocation::new(
        Classes::INDEX | Classes::WORKTREE,
        [
            "mv".into(),
            "--".into(),
            file.to_os_string(),
            operand.to_os_string(),
        ],
    );
    let op = WriteOp::with_paths(mv, vec![file, new]).only_if(plan.still(&repo));
    move_file(&core, &repo, op, path, source, MoveVisits::default(), &inv.cancel)
        .await
        .map(drop)
}

/// Rebind visits after each verified move, even if a later step fails.
pub(crate) async fn move_file(
    core: &AsyncCx,
    repo: &RepoHandle,
    op: WriteOp,
    path: PathBuf,
    source: Stat,
    visits: MoveVisits,
    cancel: &CancelToken,
) -> Result<u64, CmdError> {
    let interrupt = core.keep_interruptible(cancel);
    let turn = process_buffer::index_turn(core, &repo.paths().git_dir, op.touched(), cancel).await?;
    cancel.check()?;
    drop(interrupt);
    let new = op.touched()[1].clone();
    let renamed = new.under(&repo.paths().worktree);
    let (task, repo) = (core.clone(), repo.clone());
    save::uncut(core, async move {
        let _moving = task.update(|cx| sync::moving(cx, &path))?;
        let write = process_buffer::run_with_turn(&task, &repo, GitRun::Write(op), Some(turn)).await?;
        let moved = if_present(task.services().vfs.lstat(&renamed).await)
            .map_err(|err| CmdError::user(err.to_string()))?;
        if moved.is_none_or(|stat| stat.kind != source.kind || stat.id != source.id) {
            return Err(safety::file_changed(&new));
        }
        task.update(|cx| visits.moved(cx, &path, &renamed))?;
        Ok(write.write)
    })
    .await?
}

/// Overlay mode preserves files absent from the chosen revision.
async fn file_checkout(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = menus::repository(&core, &inv).await?;
    let head = safety::checking(&core, &inv, Head::read(&repo)).await?;
    let file = crate::pickers::read_tracked_file(&core, &inv, &repo, "Checkout file").await?;
    let rev = revision::read_rev(
        &core,
        &inv,
        &repo,
        &format!("Checkout {} from revision: ", file.label()),
        Some("HEAD"),
    )
    .await?;
    let source = match rev.as_ref() {
        "-" => "@{-1}",
        rev => rev,
    };
    let (commit, plan) = safety::confirm_checkout(&core, &inv, &repo, &head, source, &file).await?;
    let op = file_op(
        Classes::INDEX | Classes::WORKTREE,
        &[
            "restore",
            "--source",
            &commit,
            "--staged",
            "--worktree",
            "--overlay",
            "--",
        ],
        vec![file],
    )
    .only_if(plan.still(&repo));
    process_buffer::run(&core, &repo, GitRun::Write(op))
        .await
        .map(drop)
}

fn clean_visit(cx: &mut Cx<'_>, b: BufferId) -> Option<PathBuf> {
    let ed = cx.editor();
    ed.flush(b);
    let buffer = ed.buffers.get(b)?;
    if buffer.unsaved_file() {
        return None;
    }
    Some(buffer.file.as_ref()?.path.clone())
}

async fn file_restore(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = menus::repository(&core, &inv).await?;
    let visited = core.read(|r| {
        let ed = r.editor();
        if sections::ui_buffer(ed, inv.buffer).is_some() || revision::blob_of(ed, inv.buffer).is_some() {
            return None;
        }
        let b = ed.buffers.get(inv.buffer)?;
        b.file
            .as_ref()
            .map(|f| f.path.clone())
            .or_else(|| (b.props.kind.as_ref() == ned_core::buffer::kind::DIR_LISTING).then(|| b.dir.clone()))
    })?;
    let path = match visited {
        Some(path) => path,
        None => crate::pickers::read_tracked_file(&core, &inv, &repo, "Restore file")
            .await?
            .under(&repo.paths().worktree),
    };
    let file = diff_buffer::repo_path(&repo, &path)?;
    let shown = file.heading();
    // After we ask, a save must block the restore and a new buffer edit must block the reload.
    let seen = core.update(|cx| clean_visit(cx, inv.buffer))?;
    let scope = std::slice::from_ref(&file);
    let entries = safety::index_entries(&repo, scope).await?;
    let files: Vec<_> = entries.keys().cloned().collect();
    if files.is_empty() {
        return Err(CmdError::user("No tracked files to restore"));
    }
    let plan = safety::Plan::new("check it and try again")
        .index(scope, entries)
        .restore_files(&core, &repo, &files)
        .await?;
    let question = if files.len() == 1 && files[0] == file {
        format!("Restore {shown}?")
    } else {
        let directory = if shown.is_empty() {
            repo.paths().worktree.display().to_string()
        } else {
            shown.to_string()
        };
        let noun = if files.len() == 1 { "file" } else { "files" };
        format!("Restore {} tracked {noun} in {directory}?", files.len())
    };
    if !confirm(&core, &inv, &question).await? {
        return Err(CmdError::user("Abort"));
    }
    let op = WriteOp::discard(&files).only_if(plan.still(&repo));
    process_buffer::run(&core, &repo, GitRun::Write(op)).await?;
    let Some(seen) = seen else { return Ok(()) };
    let edited = core.update(|cx| {
        let edited = clean_visit(cx, inv.buffer).as_ref() != Some(&seen);
        if edited {
            cx.editor().message(format!(
                "{shown} was edited while git restored it: \\[buffer.revert] reads the restored file"
            ));
        }
        edited
    })?;
    if edited {
        return Ok(());
    }
    let opts = ned_core::files::revert::RevertOpts {
        noconfirm: true,
        preserve_modes: true,
    };
    ned_core::files::revert::revert(&core, inv.buffer, opts, &inv.cancel).await?;
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    define_predicate(
        reg,
        "git_has_head",
        Predicate::Key(|k| {
            sections::repo_of(k.editor(), k.buffer()).is_none_or(|repo| !repo.snapshot().head.unborn)
        }),
    )?;
    let commands: [(&str, &str, AsyncRun); 21] = [
        (
            "git.commit",
            "Open the commit menu, or the commit message being edited.",
            |c, i, a| Box::pin(commit_menu(c, i, a)),
        ),
        ("git.commit_create", "Commit the staged changes.", |c, i, a| {
            Box::pin(create(c, i, a))
        }),
        (
            "git.commit_extend",
            "Amend the last commit with the staged changes, keeping its message.",
            |c, i, a| Box::pin(shaped(c, i, a)),
        ),
        (
            "git.commit_amend",
            "Amend the last commit and edit its message.",
            |c, i, a| Box::pin(shaped(c, i, a)),
        ),
        (
            "git.commit_reword",
            "Edit the last commit's message only.",
            |c, i, a| Box::pin(shaped(c, i, a)),
        ),
        (
            "git.commit_fixup",
            "Make a fixup commit of a commit. The target defaults to the commit at point.",
            |c, i, a| Box::pin(shaped(c, i, a)),
        ),
        (
            "git.commit_squash",
            "Make a squash commit of a commit. The target defaults to the commit at point.",
            |c, i, a| Box::pin(shaped(c, i, a)),
        ),
        (
            "git.commit_alter",
            "Make an amend! commit of a commit, editing its message. The target defaults to the commit at point.",
            |c, i, a| Box::pin(shaped(c, i, a)),
        ),
        (
            "git.commit_augment",
            "Make a squash commit of a commit, editing its message. The target defaults to the commit at point.",
            |c, i, a| Box::pin(shaped(c, i, a)),
        ),
        (
            "git.commit_revise",
            "Make a reword! commit of a commit. The target defaults to the commit at point.",
            |c, i, a| Box::pin(shaped(c, i, a)),
        ),
        (
            "git.commit_instant_fixup",
            "Fix a commit up with the staged changes and rebase it in. The target defaults to the commit at point.",
            |c, i, a| Box::pin(shaped(c, i, a)),
        ),
        (
            "git.commit_instant_squash",
            "Squash the staged changes into a commit and rebase it in. The target defaults to the commit at point.",
            |c, i, a| Box::pin(shaped(c, i, a)),
        ),
        (
            "git.file_dispatch",
            "Open the menu of git commands on the visited file.",
            |c, i, a| Box::pin(file_dispatch(c, i, a)),
        ),
        ("git.file_stage", "Stage the visited file.", |c, i, a| {
            Box::pin(file_stage(c, i, a))
        }),
        ("git.file_unstage", "Unstage the visited file.", |c, i, a| {
            Box::pin(file_unstage(c, i, a))
        }),
        (
            "git.file_untrack",
            "Stop tracking the visited file. The file defaults to the file at point.",
            |c, i, a| Box::pin(file_untrack(c, i, a)),
        ),
        (
            "git.file_rename",
            "Rename the visited file with git. The file defaults to the file at point.",
            |c, i, a| Box::pin(file_rename(c, i, a)),
        ),
        (
            "git.file_delete",
            "Delete the visited file with git.",
            |c, i, a| Box::pin(file_delete(c, i, a)),
        ),
        (
            "git.file_checkout",
            "Check out one file from a revision. The file heading, hunk or visited file supplies the default \
             file. The revision defaults to the ref or commit at point, then HEAD.",
            |c, i, a| Box::pin(file_checkout(c, i, a)),
        ),
        (
            "git.file_restore",
            "Discard the unstaged changes of the visited file or directory (git restore). In a Git buffer, \
             the file prompt defaults to the file at point.\n\nOnly a directory listing selects a directory. \
             In terminals and scratch buffers, choose a tracked file.",
            |c, i, a| Box::pin(file_restore(c, i, a)),
        ),
        (
            "git.blame_menu",
            "Open the blame menu for the current file or blob. Toggle blame line, copy the current commit, \
             or trace the commits that added or removed its lines.",
            |c, i, _| Box::pin(crate::blame::menu(c, i)),
        ),
    ];
    for (name, doc, run) in commands {
        reg.command(CommandDef::anywhere(name, doc, Handler::Async(run)))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extend_replaces_head_but_fixups_make_new_commits() {
        let amends = |name| {
            Shape::of(name, &[])
                .unwrap()
                .commit_args("abc", &[], false)
                .iter()
                .any(|arg| arg == "--amend")
        };
        assert!(amends("git.commit_extend"));
        assert!(amends("git.commit_reword"));
        assert!(!amends("git.commit_fixup"));
        assert!(!amends("git.commit_alter"));
        assert!(!amends("git.commit_revise"));
    }

    #[test]
    fn instant_commits_sign_the_replay_and_skip_both_sets_of_hooks() {
        let menu = ["--signoff", "--no-verify", "--gpg-sign=key"].map(str::to_owned);
        for name in ["git.commit_instant_fixup", "git.commit_instant_squash"] {
            let shape = Shape::of(name, &menu).unwrap();
            let args = shape.commit_args("abc", &menu, false);
            assert!(args.contains(&"--no-gpg-sign".to_owned()));
            assert!(!args.contains(&menu[2]));
            assert!(args.contains(&menu[1]));
            assert!(shape.then("--root", &menu).unwrap().ends_with(&[
                menu[1].clone(),
                menu[2].clone(),
                "--root".to_owned()
            ]));
        }
        let fixup = Shape::of("git.commit_instant_fixup", &menu).unwrap();
        assert!(
            fixup
                .commit_args("abc", &menu, false)
                .contains(&"--fixup=amend:abc".to_owned())
        );
    }

    #[test]
    fn squash_honours_reedit() {
        let menu = ["--reedit-message=HEAD".to_owned()];
        for name in ["git.commit_squash", "git.commit_instant_squash"] {
            let args = Shape::of(name, &menu).unwrap().commit_args("abc", &menu, false);
            assert!(args.ends_with(&["--edit".to_owned(), menu[0].clone()]));
        }
        let instant = Shape::of("git.commit_instant_squash", &menu).unwrap();
        assert!(
            instant
                .commit_args("abc", &menu, true)
                .ends_with(&["--no-edit".to_owned(), menu[0].clone()])
        );
    }

    #[test]
    fn reword_cannot_take_all() {
        let mut spec = menu::MenuSpec::new(COMMIT_MENU, "Commit");
        spec.switches.push(menu::Switch {
            id: "--all".into(),
            key: "-a".into(),
            arg: "--all".into(),
            stored_as: None,
            exclusive: None,
            desc: "All".into(),
            detail: 1,
        });
        let mut args = vec![Arc::from("--all")];
        assert!(crate::arguments::select(&spec, "git.commit_reword", &mut args).is_err());
        assert!(crate::arguments::select(&spec, "git.commit_amend", &mut args).is_ok());
        assert_eq!(&*args[0], "--all");
        crate::arguments::select(&spec, "git.commit_revise", &mut args).unwrap();
        assert!(args.is_empty());
        assert_eq!(
            Shape::of("git.commit_revise", &[])
                .unwrap()
                .commit_args("abc", &["--verbose".to_owned()], false),
            ["--fixup=reword:abc", "--edit", "--verbose"]
        );
    }
}
