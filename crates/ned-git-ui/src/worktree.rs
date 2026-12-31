// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Sparse worktrees need their own sparse settings before the first checkout.
//! On failure, remove a partial checkout only if it still holds just what Git wrote.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use ned_base::{BufferId, CancelToken, FrameId, ViewId};
use ned_complete::pickers::spaces;
use ned_complete::session::{Choice, EmptyInput, SessionSpec, SortOrder, pick, pick_paths};
use ned_complete::source::fixed::StaticSource;
use ned_complete::source::{Candidate, CandidateBatch, CandidateSink, Category, Source, SourceRequest};
use ned_core::command::MANY_SEPARATOR;
use ned_core::command::args::{ArgSpec, ArgValue, Args};
use ned_core::files::{FileBinding, save, sync, visit};
use ned_core::list::index::Target::Dir;
use ned_core::option::opt;
use ned_core::prompt::{Asker, ask_file_in};
use ned_core::redisplay::modeline::RunningActivity;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::PendingMenuInput;
use ned_core::runtime::waits::EntryGuard;
use ned_core::space;
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Editor, Handler, Invocation};
use ned_git::cli::Invocation as GitInvocation;
use ned_git::parse::quoted_path::RepoPath;
use ned_git::repo::class::Classes;
use ned_git::worktree::{WorktreeInfo, WorktreesQuery, valid_branch_name};
use ned_git::{RepoHandle, RepoPaths, WriteOp};
use ned_platform::fs::local::CreationId;
use ned_platform::fs::ssh::{self, RemoteName};
use ned_platform::fs::{EntryId, FileKind, Vfs, if_present};
use ned_platform::remote::names::{host_path_of_bytes, join_reported};
use tokio_util::bytes::Bytes;

use crate::AsyncRun;
use crate::branch::{self, ref_names};
use crate::menus::{
    self, RefInput, args_of, choose_ref, confirm, read_git, read_git_bytes, read_text, repository, run_git,
};
use crate::process_buffer::{self, GitRun};
use crate::safety::{Lost, Plan, chosen_commit, commit_with_cancel as commit_of, count, run_git_if};
use crate::stash::{TempIndex, nul_paths};
use crate::{sections, status};

ned_core::declare_options! {
    /// Whether the worktree commands show a worktree in a space of its own.
    ///
    /// Making a worktree (`Z b`, `Z c`, `Z s`, `b w`, `b W`) makes a space named after its branch, shows it
    /// in the frame and the worktree's status there; visiting one (`Z g`) switches to the space made for
    /// it, else makes one. The space stays an ordinary space. The menus' `-s` switch (`In a space`) starts
    /// as this says, whatever value was set or saved for the menu, and pressing it flips it for that run; a
    /// command run with `\[command.execute]` or a key follows this. `agents.new_worktree` follows it too: its
    /// agent starts in the new space, which the frame shows unless you went on during a slow checkout.
    pub WORKTREE_SPACE: bool = "git.worktree_space", default false, scopes GLOBAL, example true;
}

const MENU: &str = "git.worktree";

const SPACE_SWITCH: &str = "--space";

const WORKTREE: Classes = Classes::REFS.union(Classes::CONFIG).union(Classes::WORKTREE);

const HISTORY: &str = "git-worktree";

pub(crate) fn sibling(top: &Path, branch: &str) -> PathBuf {
    let name = top
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let branch: String = branch
        .chars()
        .map(|c| if c == '/' || c.is_whitespace() { '-' } else { c })
        .collect();
    let parent = top.parent().unwrap_or(top);
    parent.join(format!("{name}-{branch}"))
}

pub(crate) fn git_sibling(top: &Path, commit: &str) -> PathBuf {
    let name = top
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let prefix = name.split('_').next().unwrap_or_default();
    let parent = top.parent().unwrap_or(top);
    parent.join(format!("{prefix}_{}", commit.replace('/', "-")))
}

async fn read_directory(
    core: &AsyncCx,
    inv: &Invocation,
    prompt: &str,
    offered: &Path,
) -> Result<PathBuf, CmdError> {
    crate::suffixes::read_directory_in(core, inv, prompt, offered, HISTORY).await
}

/// Git reports paths on the worktree's host. The editor opens those paths through the same connection.
pub(crate) async fn worktrees(repo: &RepoHandle, cancel: CancelToken) -> Result<Vec<WorktreeInfo>, CmdError> {
    let mut all = repo
        .read(WorktreesQuery, cancel)
        .await
        .map_err(sections::git_error)?;
    if let Some(host) = RemoteName::parse(&repo.paths().worktree) {
        for wt in &mut all {
            let printed = wt.path.as_os_str().as_encoded_bytes();
            wt.path = host.with_path(&host_path_of_bytes(printed)).to_path();
        }
    }
    Ok(all)
}

fn git_directory(repo: &RepoHandle, dir: &Path) -> Result<OsString, CmdError> {
    crate::suffixes::git_path(&repo.paths().worktree, dir)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shown {
    Here,
    NewSpace,
    /// In the space made for the worktree, else a new one.
    Space,
}

impl Shown {
    fn made(core: &AsyncCx, inv: &Invocation) -> Result<Shown, CmdError> {
        Ok(if in_space(core, inv)? {
            Shown::NewSpace
        } else {
            Shown::Here
        })
    }

    fn visited(core: &AsyncCx, inv: &Invocation) -> Result<Shown, CmdError> {
        Ok(if in_space(core, inv)? {
            Shown::Space
        } else {
            Shown::Here
        })
    }
}

/// The menu switch overrides the option for one invocation.
fn in_space(core: &AsyncCx, inv: &Invocation) -> Result<bool, CmdError> {
    let menu = [MENU, branch::MENU]
        .into_iter()
        .find(|menu| menus::from_menu(inv, menu));
    match menu {
        Some(menu) => Ok(args_of(core, inv, menu)?.iter().any(|a| a == SPACE_SWITCH)),
        None => Ok(core.read(|r| opt(r.editor(), WORKTREE_SPACE, BufferId::default(), ViewId::default()))?),
    }
}

fn space_name(branch: Option<&str>, top: &Path) -> String {
    match (branch, top.file_name()) {
        (Some(branch), _) => branch.to_owned(),
        (None, Some(name)) => name.to_string_lossy().into_owned(),
        (None, None) => top.to_string_lossy().into_owned(),
    }
}

fn make_space(
    ed: &mut Editor,
    repo: &RepoHandle,
    checkout: Option<CreationId>,
) -> Result<space::SpaceId, CmdError> {
    let top = &repo.paths().worktree;
    let name = space_name(repo.snapshot().head.branch.as_deref(), top);
    let id = space::create(ed, &space::free_name(ed, &name))?;
    space::set_worktree(ed, id, Some(top.clone()))?;
    if checkout.is_some() {
        space::set_checkout(ed, id, checkout)?;
    }
    Ok(id)
}

fn enter_space(
    ed: &mut Editor,
    frame: FrameId,
    repo: &RepoHandle,
    checkout: Option<CreationId>,
    find: bool,
) -> CmdResult {
    let top = &repo.paths().worktree;
    let found = find
        .then(|| space::for_worktree(ed, top, checkout).or_else(|| showing(ed, frame, top, checkout)))
        .flatten();
    let id = match found {
        Some(id) => id,
        None => make_space(ed, repo, checkout)?,
    };
    // A space showing this worktree may still belong to another checkout.
    if checkout.is_some() && space::worktree(ed, id).as_deref() == Some(top.as_path()) {
        space::set_checkout(ed, id, checkout)?;
    }
    Ok(space::switch(ed, frame, id)?)
}

/// Remember the worktree so the next visit finds this space even if its contents change.
fn showing(
    ed: &mut Editor,
    frame: FrameId,
    top: &Path,
    checkout: Option<CreationId>,
) -> Option<space::SpaceId> {
    let own = space::space_of(ed, frame);
    let id = std::iter::once(own)
        .chain(space::by_recency(ed, frame))
        .find(|&id| {
            space::may_be_checkout(ed, id, top, checkout)
                && spaces::shown_repo(ed, id).is_some_and(|repo| repo.paths().worktree == top)
        })?;
    if space::worktree(ed, id).is_none() {
        space::set_worktree(ed, id, Some(top.to_path_buf())).ok()?;
    }
    Some(id)
}

/// A recreated worktree can reuse both the path and the inode of its Git directory.
async fn checkout_of(core: &AsyncCx, repo: &RepoHandle) -> Option<CreationId> {
    let paths = repo.paths();
    if ned_git::remote::is_remote(&paths.worktree) {
        return None;
    }
    let git_dir = paths.git_dir.clone();
    let cpu = core.services().cpu.clone();
    cpu.run(ned_base::Prio::Io, CancelToken::detached(), move |_| {
        ned_platform::fs::local::path_creation_id(&git_dir).ok().flatten()
    })
    .await
    .ok()
    .flatten()
}

async fn show_status(
    core: &AsyncCx,
    inv: &Invocation,
    source: &RepoHandle,
    path: &Path,
    selected: Option<&EntryId>,
    shown: Shown,
) -> CmdResult {
    let repo = sections::repo(core, path).await?;
    if repo.paths().common_dir != source.paths().common_dir {
        return Err(CmdError::user("No applicable worktree"));
    }
    let check = async {
        // Discovery walks up to the parent checkout if a nested worktree disappears.
        let vfs = &*core.services().vfs;
        let root = ned_platform::remote::wsl::job_dir(ned_platform::remote::wsl::Feature::Git, path);
        if !vfs
            .canonicalize(&root)
            .await
            .is_ok_and(|root| root == repo.paths().worktree)
        {
            return Err(CmdError::user("No applicable worktree"));
        }
        if let Some(selected) = selected {
            let ids = vfs.entry_ids(vec![path.join(".git")]).await;
            if !matches!(ids.as_deref(), Ok([Ok(id)]) if id == selected) {
                return Err(CmdError::user("No applicable worktree"));
            }
        }
        Ok(if shown == Shown::Here {
            None
        } else {
            checkout_of(core, &repo).await
        })
    };
    let checkout = RunningActivity::begin(core, "git.worktree", "Checking worktree".into())?
        .wait(inv, check)
        .await??;
    if shown != Shown::Here {
        core.update(|cx| enter_space(cx.editor(), inv.frame, &repo, checkout, shown == Shown::Space))??;
    }
    status::open_status_if(core.clone(), repo.clone(), true, |ed| {
        if let Some(b) = sections::find_view(ed, &repo, status::STATUS_MODE)
            && let Some(tab) = ed.frames.get(inv.frame).and_then(|f| f.tab())
            && let Some(view) = sections::windows_showing(ed, b)
                .into_iter()
                .find(|v| tab.shows(*v))
        {
            return ned_core::view::ops::select(ed, view).is_err();
        }
        true
    })
    .await
    .map(drop)
}

async fn read_checkout(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    prompt: &str,
    default: Option<&str>,
) -> Result<(branch::RefNames, String), CmdError> {
    let (names, trees) = futures_util::try_join!(ref_names(repo), worktrees(repo, inv.cancel.clone()))?;
    let taken: Vec<String> = trees
        .into_iter()
        .filter_map(|w| w.branch)
        .map(|b| b.strip_prefix("refs/heads/").map_or(b.clone(), str::to_owned))
        .collect();
    let available = |name: &str| {
        let branch = names.worktree_rev(name);
        !taken.iter().any(|b| b == branch)
    };
    let offered: Vec<String> = names.all().into_iter().filter(|name| available(name)).collect();
    let point = crate::point::AtPoint::read(core, inv)?;
    let at_point = point
        .full_ref()
        .filter(|name| offered.contains(name))
        .or_else(|| point.revision().filter(|r| available(r)).map(str::to_owned));
    let rev = crate::menus::choose_with_history(
        core,
        Asker::of(inv),
        prompt,
        &offered,
        at_point.as_deref().or(default),
        false,
        Some(crate::menus::REVISION_HISTORY),
    )
    .await?;
    crate::menus::check_rev(&rev)?;
    Ok((names, rev))
}

async fn checkout(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let shown = Shown::made(&core, &inv)?;
    let repo = repository(&core, &inv).await?;
    let (names, rev) = read_checkout(&core, &inv, &repo, "In new worktree; checkout", None).await?;
    let rev = names.worktree_rev(&rev);
    let sibling = git_sibling(&repo.paths().worktree, rev);
    let dir = read_directory(
        &core,
        &inv,
        &format!("Checkout {rev} in new worktree: "),
        &sibling,
    )
    .await?;
    let path = git_directory(&repo, &dir)?;
    run_git(
        &core,
        &repo,
        WORKTREE,
        &["worktree".into(), "add".into(), path, rev.into()],
    )
    .await?;
    show_status(&core, &inv, &repo, &dir, None, shown).await
}

async fn branch(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let shown = Shown::made(&core, &inv)?;
    let repo = repository(&core, &inv).await?;
    let names = ref_names(&repo).await?;
    let name = read_text(&core, &inv, "Create branch: ", "", None).await?;
    let name = name.trim();
    if name.is_empty() {
        return Err(CmdError::user("No branch name given"));
    }
    let start = choose_ref(
        &core,
        &inv,
        &format!("Create {name} starting at"),
        &names.all(),
        names.current.as_deref(),
        RefInput::Revision,
    )
    .await?;
    let offered = git_sibling(&repo.paths().worktree, name);
    let dir = read_directory(&core, &inv, "Create worktree: ", &offered).await?;
    let path = git_directory(&repo, &dir)?;
    // Worktree add passes -b's value to git branch, where it could become an option.
    if !valid_branch_name(name) {
        return Err(CmdError::UserLiteral(
            format!("Not a valid branch name: {name}").into(),
        ));
    }
    if let Err(err) = run_git(
        &core,
        &repo,
        WORKTREE,
        &[
            "worktree".into(),
            "add".into(),
            "-b".into(),
            name.into(),
            path,
            start.into(),
        ],
    )
    .await
    {
        if names.local.iter().any(|branch| branch == name) {
            return Err(err);
        }
        return Err(worktree_add_error(err, branch_left_behind(&repo, name)).await);
    }
    show_status(&core, &inv, &repo, &dir, None, shown).await
}

pub struct NewWorktree {
    repo: RepoHandle,
    /// The commit the branch starts at: the one checked out in `repo` when the command began.
    start: String,
    branch: String,
    dir: PathBuf,
}

pub struct MadeWorktree {
    space: Option<(RepoHandle, Option<CreationId>)>,
}

impl NewWorktree {
    /// Read everything, including `also`, before prompting so typed-ahead answers reach the right prompt.
    pub async fn ask<T>(
        core: &AsyncCx,
        inv: &Invocation,
        from: Option<&Path>,
        also: impl Future<Output = Result<T, CmdError>>,
    ) -> Result<(Self, T), CmdError> {
        let reading = async {
            let repo = match from {
                Some(dir) => sections::repo(core, dir).await?,
                None => repository(core, inv).await?,
            };
            let start = commit_of(&repo, "HEAD", &inv.cancel)
                .await?
                .ok_or_else(|| CmdError::user("No commit yet to start a branch from"))?;
            let taken = ref_names(&repo).await?.local;
            Ok((repo, start, taken, also.await?))
        };
        let ((repo, start, taken, also), asker) =
            menus::lookup_choices(core, inv, "New worktree — reading the repository", reading).await?;
        let branch = menus::read_text_as(core, asker, "Create branch: ", "", None)
            .await?
            .trim()
            .to_owned();
        let refusal = if branch.is_empty() {
            Some("No branch name given".to_owned())
        } else if !valid_branch_name(&branch) {
            Some(format!("Not a valid branch name: {branch}"))
        } else if taken.contains(&branch) {
            Some(format!("Branch {branch} already exists"))
        } else {
            None
        };
        if let Some(refusal) = refusal {
            return Err(CmdError::UserLiteral(refusal.into()));
        }
        let offered = git_sibling(&repo.paths().worktree, &branch);
        let dir = read_directory(core, inv, "Create worktree: ", &offered).await?;
        let worktree = Self {
            repo,
            start,
            branch,
            dir,
        };
        Ok((worktree, also))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn checkout_label(&self) -> String {
        format!(
            "The worktree is at {} on branch {}",
            path_label(&self.dir),
            self.branch
        )
    }

    fn kept(&self, err: &CmdError) -> CmdError {
        CmdError::UserLiteral(format!("{err}. {}", worktree_at(&self.dir)).into())
    }

    /// Leave the branch and worktree in place on failure. The branch may already be in use elsewhere.
    pub async fn make(&self, core: &AsyncCx, inv: &Invocation) -> Result<MadeWorktree, CmdError> {
        let name = self.dir.file_name().map_or(self.dir.as_path(), Path::new);
        // Keep the interrupt key active until checkout verification finishes.
        let _making = RunningActivity::begin(
            core,
            "git.worktree",
            format!("Creating worktree {}", path_label(name)),
        )?;
        let argv: [OsString; 6] = [
            "worktree".into(),
            "add".into(),
            "-b".into(),
            self.branch.clone().into(),
            git_directory(&self.repo, &self.dir)?,
            self.start.clone().into(),
        ];
        let add = WriteOp::raw(GitInvocation::new(WORKTREE, argv));
        let add = GitRun::Stoppable(add, inv.cancel.clone());
        if let Err(err) = process_buffer::run(core, &self.repo, add).await {
            return Err(self.left_behind(err).await);
        }
        let made = self.checked(core, inv).await;
        // Git can succeed even after cancellation.
        inv.cancel
            .check()
            .map_err(|_| self.kept(&CmdError::user("Cancelled")))?;
        made.map_err(|err| self.kept(&err))
    }

    /// A hook or another Git process may have moved the branch.
    async fn checked(&self, core: &AsyncCx, inv: &Invocation) -> Result<MadeWorktree, CmdError> {
        let branch = &self.branch;
        let checkout = self.checkout(inv.cancel.clone()).await?;
        let Some(head) = checkout.and_then(|wt| wt.head) else {
            let err = format!("Branch {branch} is not checked out there");
            return Err(CmdError::UserLiteral(err.into()));
        };
        if head != self.start {
            let (head, start) = (status::short_oid(&head), status::short_oid(&self.start));
            let err = format!("Branch {branch} is at {head} instead of {start}");
            return Err(CmdError::UserLiteral(err.into()));
        }
        let space = if in_space(core, inv)? {
            let repo = sections::repo(core, &self.dir).await?;
            let checkout = checkout_of(core, &repo).await;
            Some((repo, checkout))
        } else {
            None
        };
        Ok(MadeWorktree { space })
    }

    fn reference(&self) -> String {
        format!("refs/heads/{}", self.branch)
    }

    async fn checkout(&self, cancel: CancelToken) -> Result<Option<WorktreeInfo>, CmdError> {
        let reference = self.reference();
        let all = worktrees(&self.repo, cancel).await?;
        Ok(all.into_iter().find(|wt| wt.branch.as_ref() == Some(&reference)))
    }

    async fn left_behind(&self, err: CmdError) -> CmdError {
        worktree_add_error(err, async {
            if let Ok(Some(checkout)) = self.checkout(CancelToken::detached()).await {
                return Some(worktree_at(&checkout.path));
            }
            branch_left_behind(&self.repo, &self.branch).await
        })
        .await
    }
}

/// Git can create the branch before it finds that the directory is taken.
async fn branch_left_behind(repo: &RepoHandle, name: &str) -> Option<String> {
    let reference = format!("refs/heads/{name}");
    matches!(
        commit_of(repo, &reference, &CancelToken::detached()).await,
        Ok(Some(_))
    )
    .then(|| format!("Branch {name} exists now"))
}

/// Bound the search for leftovers so a stopped job can return promptly.
/// Dropping a repository read stops its Git process.
async fn worktree_add_error(err: CmdError, check: impl Future<Output = Option<String>>) -> CmdError {
    let detail = match err {
        CmdError::Stopped(_) => tokio::time::timeout(Duration::from_secs(1), check)
            .await
            .ok()
            .flatten(),
        CmdError::Quit | CmdError::Cancelled => None,
        _ => check.await,
    };
    let Some(detail) = detail else {
        return err;
    };
    let message = format!("{err}. {detail}").into();
    match err {
        CmdError::Stopped(_) => CmdError::Stopped(message),
        _ => CmdError::UserLiteral(message),
    }
}

impl MadeWorktree {
    pub fn enter(&self, ed: &mut Editor, frame: FrameId) -> CmdResult {
        match &self.space {
            Some((repo, checkout)) => enter_space(ed, frame, repo, *checkout, false),
            None => Ok(()),
        }
    }

    /// Prepare the space without showing it until a frame switches to it.
    pub fn enter_later(&self, ed: &mut Editor, buffer: BufferId) -> CmdResult {
        let Some((repo, checkout)) = &self.space else {
            return Ok(());
        };
        let id = make_space(ed, repo, *checkout)?;
        space::open_on(ed, id, buffer)?;
        Ok(())
    }
}

fn worktree_at(dir: &Path) -> String {
    format!("The worktree is at {}", path_label(dir))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Visit,
    Unlocked,
    Locked,
    /// Any linked worktree, including one moved by hand.
    Linked,
    Prunable,
}

impl Target {
    pub(crate) fn named(name: &str) -> Option<Self> {
        Some(match name {
            "worktree_visit" => Self::Visit,
            "worktree_unlocked" => Self::Unlocked,
            "worktree_locked" => Self::Locked,
            "worktree_linked" => Self::Linked,
            _ => return None,
        })
    }

    /// Git lists the main worktree first. Only later entries are linked worktrees.
    fn accepts(self, index: usize, wt: &WorktreeInfo) -> bool {
        match self {
            Self::Visit => !wt.bare && wt.prunable.is_none(),
            Self::Unlocked => index > 0 && wt.locked.is_none() && wt.prunable.is_none(),
            Self::Locked => index > 0 && wt.locked.is_some(),
            Self::Linked => index > 0,
            Self::Prunable => index > 0 && wt.locked.is_none() && wt.prunable.is_some(),
        }
    }

    fn among(self, all: Vec<WorktreeInfo>) -> Vec<WorktreeInfo> {
        all.into_iter()
            .enumerate()
            .filter_map(|(index, wt)| self.accepts(index, &wt).then_some(wt))
            .collect()
    }

    pub(crate) fn matches_any(self, all: &[WorktreeInfo]) -> bool {
        all.iter().enumerate().any(|(i, wt)| self.accepts(i, wt))
    }
}

/// Linked checkouts can share both the common directory and HEAD. Remember
/// their own .git entries while the picker is open.
fn visit_checkouts(
    choices: &mut Vec<WorktreeInfo>,
    ids: Vec<io::Result<EntryId>>,
) -> HashMap<PathBuf, EntryId> {
    let mut checkouts = HashMap::new();
    let mut ids = ids.into_iter();
    choices.retain(|wt| {
        match ids.next().map(if_present) {
            Some(Ok(Some(id))) => {
                checkouts.insert(wt.path.clone(), id);
            }
            // Git does not mark a missing locked checkout prunable. Only
            // confirmed absence should move the default away from that row.
            Some(Ok(None)) if wt.locked.is_some() => return false,
            _ => {}
        }
        true
    });
    checkouts
}

/// Hold early answers until the fresh listing is ready and the prompt can open.
async fn prompt_worktrees(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    action: &str,
    target: Target,
) -> Result<(Vec<WorktreeInfo>, Rc<PendingMenuInput>), CmdError> {
    crate::log::will_select(core, inv)?;
    let input = core.update(|cx| PendingMenuInput::begin(cx, inv))?;
    let eligible = menus::read_choices(
        core,
        inv,
        &input,
        format!("{action} — reading worktrees"),
        async { Ok(target.among(worktrees(repo, inv.cancel.clone()).await?)) },
    )
    .await?;
    if eligible.is_empty() {
        return Err(CmdError::user(if target == Target::Prunable {
            "No stale worktree entries"
        } else {
            "No applicable worktree"
        }));
    }
    Ok((eligible, input))
}

fn worktree_at_point<'a>(point: &crate::point::AtPoint, choices: &'a [WorktreeInfo]) -> Option<&'a Path> {
    let branch = point.full_ref();
    choices
        .iter()
        .find(|wt| point.directory.as_ref() == Some(&wt.path) || (branch.is_some() && branch == wt.branch))
        .map(|wt| wt.path.as_path())
}

fn worktree_row(path: PathBuf) -> Candidate {
    Candidate::new(path_label(&path)).with_target(Dir(path))
}

async fn read_worktree(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    prompt: &str,
    target: Target,
) -> Result<PathBuf, CmdError> {
    let point = crate::point::AtPoint::read(core, inv)?;
    let (choices, input) = prompt_worktrees(core, inv, repo, prompt, target).await?;
    let default = worktree_at_point(&point, &choices).or_else(|| {
        choices
            .iter()
            .map(|wt| wt.path.as_path())
            .find(|path| *path != repo.paths().worktree)
    });
    let label = default.map(path_label);
    let default = default.map(Path::to_owned);
    let rows = choices.into_iter().map(|wt| worktree_row(wt.path)).collect();
    input.opened();
    drop(input);
    match menus::pick_candidate(core, inv, prompt, rows, label.as_deref()).await? {
        Choice::Candidate(Candidate {
            target: Some(Dir(path)),
            ..
        }) => Ok(path),
        Choice::Input(text) if text.is_empty() => {
            default.ok_or_else(|| CmdError::user("No worktree selected"))
        }
        _ => Err(CmdError::user("No worktree selected")),
    }
}

/// Ordinary absolute paths display directly. Quote unusual names so each label fits on one row.
fn path_label(path: &Path) -> String {
    match path.to_str() {
        Some(text) if !text.starts_with('"') && !text.chars().any(char::is_control) => text.to_owned(),
        _ => format!("{path:?}"),
    }
}

/// Resolve the existing prefix before the move. A path such as linked/../dest
/// may stop resolving as soon as Git renames linked.
async fn resolved(vfs: &dyn Vfs, path: &Path) -> io::Result<PathBuf> {
    let mut at = path.to_owned();
    let mut missing: Vec<PathBuf> = Vec::new();
    loop {
        match vfs.canonicalize(&at).await {
            Ok(mut real) => {
                for part in missing.iter().rev() {
                    real = join_reported(&real, part);
                }
                return Ok(real);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let host = RemoteName::parse(&at);
                let path = host.as_ref().map_or(at.as_path(), RemoteName::path);
                let Some((parent, name)) = ssh::parent(&at).zip(path.file_name()) else {
                    return Err(err);
                };
                missing.push(PathBuf::from(name));
                at = parent;
            }
            Err(err) => return Err(err),
        }
    }
}

/// The administrative directory stays put, even when Git rewrites a relative .git file.
async fn linked_dir(vfs: &dyn Vfs, root: &Path) -> io::Result<PathBuf> {
    let data = vfs.read_max(&root.join(".git"), 1024 * 1024).await?;
    let text = data.strip_suffix(b"\n").unwrap_or(&data);
    let text = text.strip_suffix(b"\r").unwrap_or(text);
    let path = text.strip_prefix(b"gitdir: ").ok_or(io::ErrorKind::InvalidData)?;
    let path = RepoPath::from_bytes(path).relative_in(root);
    let path = match RemoteName::parse(root) {
        Some(host) if ned_platform::path::is_posix_absolute(&path) => host.with_path(&path).to_path(),
        _ => join_reported(root, &path),
    };
    if !ned_platform::remote::names::stays_on_host(&path, root) {
        return Err(ssh::across_hosts());
    }
    vfs.canonicalize(&path).await
}

struct Visitor {
    buffer: BufferId,
    binding: FileBinding,
    relative: PathBuf,
}

struct HeldVisitors {
    _turns: Vec<save::WriteTurn>,
    _moving: EntryGuard,
    open: Vec<Visitor>,
}

fn relative_file(root: &Path, path: &Path) -> Option<PathBuf> {
    let rest = ned_platform::path::below(path, root)?;
    (!rest.as_os_str().is_empty() && rest.components().all(|part| matches!(part, Component::Normal(_))))
        .then_some(rest)
}

fn candidates(ed: &Editor, root: &Path) -> Vec<(BufferId, FileBinding)> {
    let host = RemoteName::parse(root).map(|name| name.key());
    ed.buffers
        .iter()
        .filter_map(|(id, b)| {
            let file = b.file.as_ref()?;
            let possible = match &file.canonical {
                Some(real) => ned_platform::path::below(real, root).is_some(),
                None => RemoteName::parse(&file.path).map(|name| name.key()) == host,
            };
            possible.then(|| (id, file.clone()))
        })
        .collect()
}

async fn hold_visitors(core: &AsyncCx, root: &Path, cancel: &CancelToken) -> Result<HeldVisitors, CmdError> {
    loop {
        let seen = core.read(|r| candidates(r.editor(), root))?;
        let mut open = Vec::new();
        for (buffer, binding) in &seen {
            // Confirm that an alias still points into this checkout. A draft
            // can also have a home-relative name with no cached real path.
            let path = if binding.canonical.as_ref() == Some(&binding.path) {
                binding.path.clone()
            } else {
                match resolved(&*core.services().vfs, &binding.path).await {
                    Ok(path) => path,
                    Err(err) if binding.path.starts_with(root) || binding.canonical.is_some() => {
                        return Err(CmdError::user(format!(
                            "Cannot check {}: {err}",
                            path_label(&binding.path)
                        )));
                    }
                    Err(_) => continue,
                }
            };
            if let Some(relative) = relative_file(root, &path) {
                open.push(Visitor {
                    buffer: *buffer,
                    binding: binding.clone(),
                    relative,
                });
            }
        }
        let paths = open
            .iter()
            .map(|v| (v.binding.path.as_path(), v.binding.stat.as_ref()));
        let turns = save::write_turns(core, paths, cancel).await?;
        // A save can replace an inode, or another file can open while we wait.
        if let Some(moving) = core
            .update(|cx| (candidates(cx.editor(), root) == seen).then(|| sync::moving_directory(cx, root)))?
        {
            return Ok(HeldVisitors {
                _turns: turns,
                _moving: moving?,
                open,
            });
        }
    }
}

/// A new checkout may already have taken the old name. Match late visits to
/// the verified destination before changing their binding.
async fn late_visitor(
    core: &AsyncCx,
    old: &Path,
    root: &Path,
    buffer: BufferId,
    seen: &FileBinding,
) -> Result<Option<Visitor>, CmdError> {
    // An in-progress visit may still be resolving an alias.
    if visit::wait_loaded(core, buffer, &CancelToken::detached())
        .await
        .is_err()
    {
        return Ok(None);
    }
    let Some((binding, relative, hash)) = core.read(|r| {
        let ed = r.editor();
        let file = ed.buffers.get(buffer)?.file.as_ref()?;
        let relative = relative_file(old, file.canonical.as_deref().unwrap_or(&file.path))?;
        let hash = sync::state(ed, buffer).and_then(sync::FileSync::fingerprint);
        (file.path == seen.path).then(|| (file.clone(), relative, hash))
    })?
    else {
        return Ok(None);
    };
    let vfs = &*core.services().vfs;
    let dest = join_reported(root, &relative);
    let belongs = match (&binding.stat, if_present(vfs.stat(&dest).await)) {
        (Some(was), Ok(Some(now))) if was.id.is_some() => was.id == now.id,
        // Without file IDs, identical files in two checkouts are indistinguishable.
        (Some(was), Ok(Some(now))) if now.moves_as(was) && hash.is_some() => {
            matches!(if_present(vfs.stat(old).await), Ok(None))
                && sync::fingerprint_of(core, &dest).await.ok() == hash
        }
        (None, Ok(None)) => matches!(if_present(vfs.stat(old).await), Ok(None)),
        _ => false,
    };
    Ok(belongs.then_some(Visitor {
        buffer,
        binding,
        relative,
    }))
}

async fn follow_move(core: &AsyncCx, mut held: HeldVisitors, old: &Path, root: &Path) -> CmdResult {
    let late = core.read(|r| {
        let known: HashMap<_, _> = held.open.iter().map(|v| (v.buffer, &v.binding.path)).collect();
        let mut files = candidates(r.editor(), old);
        files.retain(|(id, file)| known.get(id).copied() != Some(&file.path));
        files
    })?;
    for (buffer, seen) in late {
        if let Some(visitor) = late_visitor(core, old, root, buffer, &seen).await? {
            held.open.push(visitor);
        }
    }
    core.update(|cx| {
        for Visitor {
            buffer,
            binding,
            relative,
        } in held.open
        {
            let file = cx.editor().buffers.get(buffer).and_then(|b| b.file.as_ref());
            // A visit may have learned its canonical name. Save As can change the binding entirely.
            if file.is_some_and(|now| {
                now.path == binding.path
                    && (binding.canonical.is_none() || now.canonical == binding.canonical)
            }) {
                visit::renamed(cx, buffer, join_reported(root, &relative));
            }
        }
    })?;
    Ok(())
}

async fn move_worktree(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let from = read_worktree(&core, &inv, &repo, "Move worktree", Target::Unlocked).await?;
    let spec = ArgSpec::File {
        prompt: Arc::from(format!("Move {} to: ", path_label(&from))),
        must_exist: false,
        dir_only: true,
    };
    let ArgValue::Path(to) = ask_file_in(&core, Asker::of(&inv), &spec, &from, HISTORY).await? else {
        return Err(CmdError::user("No directory given"));
    };
    let source = git_directory(&repo, &from)?;
    let mut destination = git_directory(&repo, &to)?;
    let service = core.update(sections::service)?;
    let vfs = &*core.services().vfs;
    let prepare = async {
        let check = |err: io::Error| CmdError::user(format!("Cannot check the worktree move: {err}"));
        let old = vfs.canonicalize(&ssh::as_remote(&from)).await.map_err(check)?;
        // Git needs the path again after the rename, when linked/../dest no longer resolves.
        let mut root = resolved(vfs, &to).await.map_err(check)?;
        if root != to {
            destination = git_directory(&repo, &root)?;
        }
        if if_present(vfs.stat(&root).await)
            .map_err(check)?
            .is_some_and(|s| s.kind == FileKind::Dir)
        {
            let name = from
                .file_name()
                .ok_or_else(|| CmdError::user("No directory given"))?;
            root = join_reported(&root, Path::new(name));
        }
        let admin = linked_dir(vfs, &old).await.map_err(check)?;
        let visitors = hold_visitors(&core, &old, &inv.cancel).await?;
        let paths = RepoPaths {
            worktree: old,
            git_dir: admin,
            common_dir: repo.paths().common_dir.clone(),
        };
        Ok::<_, CmdError>((root, paths, visitors))
    };
    let (root, paths, visitors) = RunningActivity::begin(&core, "git.worktree", "Move worktree".into())?
        .wait(&inv, prepare)
        .await??;
    let git = GitInvocation::new(WORKTREE, ["worktree".into(), "move".into(), source, destination]);
    let (op, finish_move) = service.prepare_move(&repo, &paths, git);
    // The Git job outlives its caller. Keep saves waiting through verification and rebinding.
    let task = core.clone();
    save::uncut(&core, async move {
        process_buffer::run(&task, &repo, GitRun::Write(op)).await?;
        finish_move();
        if !linked_dir(&*task.services().vfs, &root)
            .await
            .is_ok_and(|dir| dir == paths.git_dir)
        {
            return Err(CmdError::user(format!(
                "Git moved the worktree but could not verify {}. Open files kept their old names",
                path_label(&root)
            )));
        }
        follow_move(&task, visitors, &paths.worktree, &root).await?;
        let (checkout, lists) = task.read(|r| {
            let ed = r.editor();
            let lists = ed.buffers.iter().any(|(_, b)| WorktreeList::matches(b, &repo));
            (sections::displayed_checkout(ed, &paths), lists)
        })?;
        if checkout.is_none() && !lists {
            return Ok(());
        }
        let new = service.open(&root).await.map_err(sections::git_error)?;
        if new.paths().git_dir != paths.git_dir {
            return Err(CmdError::user(
                "The moved worktree changed before it could be reopened",
            ));
        }
        if let Some(old) = checkout {
            task.update(|cx| sections::worktree_moved(cx, &old, &new))?;
        }
        refresh_lists(&task, &new, Some(&paths.worktree)).await;
        Ok(())
    })
    .await?
}

/// Removing the worktree also removes ignored files and the detached HEAD's reflog.
async fn delete(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let path = read_worktree(&core, &inv, &repo, "Delete worktree", Target::Unlocked).await?;
    let git_path = git_directory(&repo, &path)?;
    let input = core.update(|cx| PendingMenuInput::begin(cx, &inv))?;
    let vfs = Arc::clone(&core.services().vfs);
    let read = Lost::with_worktree(&repo, vfs, &path, &git_path);
    let lost = ned_core::command::cancellable(&inv.cancel, read).await??;
    inv.cancel.check()?;
    input.opened();
    drop(input);
    let files = match lost.ignored_files() {
        0 => String::new(),
        n => format!(" and its {}", count(n, "ignored file")),
    };
    let commits = match lost.detached_commits {
        0 => String::new(),
        n => format!(" and {} on no branch", count(n, "commit")),
    };
    let question = format!("Delete worktree {}{files}{commits}? ", path_label(&path));
    if !confirm(&core, &inv, &question).await? {
        return Err(CmdError::user("Abort"));
    }
    let mut argv: Vec<OsString> = ["worktree", "remove"].map(Into::into).into();
    if lost.has_changes() {
        if !confirm(&core, &inv, "The worktree has changes: delete them too? ").await? {
            return Err(CmdError::user("Abort"));
        }
        argv.push("--force".into());
    }
    argv.push(git_path);
    let plan = Plan::new("nothing was deleted").files(lost);
    run_git_if(&core, &repo, WORKTREE, &argv, plan).await.map(drop)
}

/// Count visits against the nearest checkout. Point takes precedence over recency,
/// even for the current checkout, which otherwise comes last.
fn status_rows(
    ed: &Editor,
    here: &Path,
    choices: Vec<WorktreeInfo>,
    point: &crate::point::AtPoint,
) -> Vec<Candidate> {
    let pointed = worktree_at_point(point, &choices).map(Path::to_owned);
    let mut ordered: Vec<_> = choices.into_iter().map(|wt| (wt.path, usize::MAX)).collect();
    let mut ranks: HashMap<_, _> = ordered
        .iter_mut()
        .map(|(path, rank)| (path.as_path(), rank))
        .collect();
    for (rank, dir) in ned_core::view::history::visited_directories(ed).enumerate() {
        for root in dir.ancestors() {
            if let Some(first) = ranks.get_mut(root) {
                **first = (**first).min(rank);
                break;
            }
        }
    }
    ordered.sort_by_key(|(path, rank)| (Some(path) != pointed.as_ref(), path == here, *rank));
    ordered.into_iter().map(|(path, _)| worktree_row(path)).collect()
}

async fn visit(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let shown = Shown::visited(&core, &inv)?;
    let point = crate::point::AtPoint::read(&core, &inv)?;
    let load = async {
        let repo = repository(&core, &inv).await?;
        let mut choices = Target::Visit.among(worktrees(&repo, inv.cancel.clone()).await?);
        let paths = choices.iter().map(|wt| wt.path.join(".git")).collect();
        let ids = core
            .services()
            .vfs
            .entry_ids(paths)
            .await
            .map_err(|err| CmdError::user(format!("Cannot check worktrees: {err}")))?;
        let checkouts = visit_checkouts(&mut choices, ids);
        if choices.is_empty() {
            return Err(CmdError::user("No applicable worktree"));
        }
        Ok((repo, choices, checkouts))
    };
    let ((repo, mut choices, checkouts), asker) =
        menus::lookup_choices(&core, &inv, "Show status for worktree — reading worktrees", load).await?;
    let rows = core.read(|r| {
        let ed = r.editor();
        if shown == Shown::Here
            && let Some(held) = space::filter(ed, inv.frame)
        {
            let excluded: HashSet<_> = sections::reusable_views(ed, status::STATUS_MODE)
                .filter(|(id, _)| !held.contains(id))
                .map(|(_, repo)| repo.paths().worktree.as_path())
                .collect();
            choices.retain(|wt| !excluded.contains(wt.path.as_path()));
        }
        status_rows(ed, &repo.paths().worktree, choices, &point)
    })?;
    if rows.is_empty() {
        return Err(CmdError::user("No other worktree"));
    }
    let source = StaticSource::new("worktrees", Category::Directory, rows);
    let spec = SessionSpec {
        require_match: true,
        empty_input: EmptyInput::First,
        sort: SortOrder::Store,
        ..SessionSpec::new("Show status for worktree: ", Rc::new(source))
    };
    let Choice::Candidate(Candidate {
        target: Some(Dir(path)),
        ..
    }) = pick(&core, asker, spec).await?
    else {
        return Err(CmdError::user("No worktree selected"));
    };
    let selected = checkouts
        .get(&path)
        .ok_or_else(|| CmdError::user("No applicable worktree"))?;
    show_status(&core, &inv, &repo, &path, Some(selected), shown).await
}

struct WorktreeList(PathBuf);

impl WorktreeList {
    fn matches(buffer: &ned_core::Buffer, repo: &RepoHandle) -> bool {
        buffer
            .ext
            .get::<Self>()
            .is_some_and(|list| list.0 == repo.paths().common_dir)
            && sections::reusable_report(buffer)
    }
}

async fn listing(repo: &RepoHandle) -> Result<String, CmdError> {
    read_git(repo, &["worktree", "list", "--verbose"]).await
}

async fn list(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let output = listing(&repo).await?;
    let name = format!("worktrees: {}", status::repo_name(&repo));
    core.update(|cx| {
        let (b, _) = sections::show_report(cx, &name, &repo.paths().worktree, &output, true)?;
        if let Some(buffer) = cx.editor().buffers.get_mut(b) {
            buffer.ext.insert(WorktreeList(repo.paths().common_dir.clone()));
        }
        Ok(())
    })?
}

/// All linked worktrees share the list. After a move, read it from the verified destination.
pub(crate) async fn refresh_lists(core: &AsyncCx, repo: &RepoHandle, moved_from: Option<&Path>) {
    let Ok(open) = core.read(|r| {
        r.editor()
            .buffers
            .iter()
            .filter_map(|(b, buffer)| WorktreeList::matches(buffer, repo).then_some(b))
            .collect::<Vec<_>>()
    }) else {
        return;
    };
    if open.is_empty() {
        return;
    }
    // A failed refresh cannot undo a successful worktree command.
    let Ok(output) = listing(repo).await else { return };
    let _ = core.update(|cx| {
        for b in open {
            let ed = cx.editor();
            ed.flush(b);
            let Some(buffer) = ed.buffers.get_mut(b).filter(|b| WorktreeList::matches(b, repo)) else {
                continue;
            };
            if let Some(old) = moved_from.filter(|old| *old == buffer.dir) {
                buffer.dir.clone_from(&repo.paths().worktree);
                if let Some(name) = old.file_name()
                    && buffer.name().as_ref() == format!("worktrees: {}", name.to_string_lossy())
                {
                    ed.buffers
                        .rename(b, &format!("worktrees: {}", status::repo_name(repo)));
                }
                sections::bind_tool(ed, b, &repo.paths().worktree);
            }
            let _ = sections::fill_report(cx, b, &output);
        }
    });
}

async fn lock(core: AsyncCx, inv: Invocation, lock: bool) -> CmdResult {
    let (verb, prompt, target) = if lock {
        ("lock", "Lock worktree", Target::Unlocked)
    } else {
        ("unlock", "Unlock worktree", Target::Locked)
    };
    let repo = repository(&core, &inv).await?;
    let path = read_worktree(&core, &inv, &repo, prompt, target).await?;
    run_git(
        &core,
        &repo,
        WORKTREE,
        &[
            "worktree".into(),
            verb.into(),
            "--".into(),
            git_directory(&repo, &path)?,
        ],
    )
    .await
    .map(drop)
}

async fn repair(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let path = read_directory(
        &core,
        &inv,
        "Repair worktree at directory: ",
        &repo.paths().worktree,
    )
    .await?;
    run_git(
        &core,
        &repo,
        WORKTREE,
        &[
            "worktree".into(),
            "repair".into(),
            "--".into(),
            git_directory(&repo, &path)?,
        ],
    )
    .await
    .map(drop)
}

async fn prune(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let (stale, input) =
        prompt_worktrees(&core, &inv, &repo, "Prune stale entries", Target::Prunable).await?;
    input.opened();
    drop(input);
    if !confirm(&core, &inv, "Prune all stale worktree entries now? ").await? {
        return Err(CmdError::Quit);
    }
    // A worktree on a drive that was taken out meanwhile would lose its index and its `HEAD` too.
    let stale = Arc::new(stale);
    let plan = Plan::new("nothing was pruned").also(move |repo| {
        let stale = Arc::clone(&stale);
        Box::pin(async move {
            let now = Target::Prunable.among(worktrees(&repo, CancelToken::detached()).await?);
            if now == *stale {
                Ok(())
            } else {
                Err(CmdError::user("The stale worktree entries changed meanwhile"))
            }
        })
    });
    let argv = ["worktree", "prune", "--expire", "now"];
    run_git_if(&core, &repo, WORKTREE, &argv, plan).await.map(drop)
}

struct Directories {
    repo: RepoHandle,
    rev: String,
    with_commas: Rc<RefCell<Vec<String>>>,
}

impl Source for Directories {
    fn name(&self) -> &str {
        "Directories"
    }
    fn category(&self) -> Category {
        Category::Custom(Arc::from("git"))
    }
    fn start(
        &self,
        cx: &mut ned_core::Cx<'_>,
        req: SourceRequest,
        sink: CandidateSink,
    ) -> Result<(), CmdError> {
        let repo = self.repo.clone();
        let rev = self.rev.clone();
        let with_commas = Rc::clone(&self.with_commas);
        cx.spawn(
            ned_core::TaskScope::Detached,
            "git worktree directories",
            move |core| {
                Box::pin(async move {
                    for recursive in [false, true] {
                        if req.cancel.is_cancelled() {
                            break;
                        }
                        let mut args = vec!["ls-tree", "-d", "-z", "--name-only"];
                        if recursive {
                            args.push("-r");
                        }
                        args.push(&rev);
                        let mut listing = crate::listing::Listing::new(&repo, &args, 0, req.cancel.clone());
                        loop {
                            match listing.next().await {
                                Ok(Some(rows)) => {
                                    let dirs = directory_candidates(rows, recursive);
                                    with_commas
                                        .borrow_mut()
                                        .extend(dirs.iter().filter(|p| p.contains(MANY_SEPARATOR)).cloned());
                                    let dirs = dirs.into_iter().map(Candidate::new).collect();
                                    if sink.push(CandidateBatch(dirs)).await.is_err() {
                                        return;
                                    }
                                }
                                Ok(None) => break,
                                Err(err) => {
                                    if !req.cancel.is_cancelled() {
                                        let _ = core.update(|cx| {
                                            cx.editor().message(format!("Cannot list directories: {err}"))
                                        });
                                    }
                                    return;
                                }
                            }
                        }
                    }
                    sink.close();
                })
            },
        );
        Ok(())
    }
}

/// The shallow pass already offered the top-level directories.
fn directory_candidates(records: Vec<Vec<u8>>, recursive: bool) -> Vec<String> {
    records
        .into_iter()
        .map(|row| String::from_utf8_lossy(&row).into_owned())
        .filter(|path| !path.is_empty() && (!recursive || path.contains('/')))
        .map(|path| format!("{path}/"))
        .collect()
}

async fn read_directories(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    rev: &str,
) -> Result<Vec<String>, CmdError> {
    let source = Rc::new(Directories {
        repo: repo.clone(),
        rev: rev.to_owned(),
        with_commas: Rc::default(),
    });
    let spec = SessionSpec {
        sort: SortOrder::Store,
        starts_unselected: true,
        ..SessionSpec::new(
            "Check out directories (separate with commas; none: the top level): ",
            source.clone(),
        )
    };
    let (answer, completed) = pick_paths(core, Asker::of(inv), spec).await?;
    Ok(directory_list(&answer, completed, &source.with_commas.borrow()))
}

pub(crate) fn directory_list(
    answer: &str,
    completed: Vec<std::ops::Range<usize>>,
    choices: &[String],
) -> Vec<String> {
    let mut dirs = Vec::new();
    let mut start = 0;
    for field in completed {
        typed_directories(&mut dirs, &answer[start..field.start], choices);
        let rest = answer[field.end..].trim_start();
        start = answer.len() - rest.strip_prefix(MANY_SEPARATOR).unwrap_or(rest).len();
        dirs.push(answer[field].to_owned());
    }
    typed_directories(&mut dirs, &answer[start..], choices);
    dirs
}

/// Only literal input can be ambiguous. Prefer a whole offered name within that input.
fn typed_directories(dirs: &mut Vec<String>, mut answer: &str, choices: &[String]) {
    while !answer.is_empty() {
        answer = answer.trim_start();
        let end = choices
            .iter()
            .filter_map(|dir| {
                let tail = answer.strip_prefix(dir.as_str())?.trim_start();
                (tail.is_empty() || tail.starts_with(MANY_SEPARATOR)).then_some(dir.len())
            })
            .max()
            .or_else(|| answer.find(MANY_SEPARATOR))
            .unwrap_or(answer.len());
        let dir = answer[..end].trim_end();
        if !dir.is_empty() {
            dirs.push(dir.to_owned());
        }
        answer = answer[end..]
            .trim_start()
            .strip_prefix(MANY_SEPARATOR)
            .unwrap_or_default();
    }
}

/// Cone mode includes files at the root even when the directory list is empty.
pub(crate) fn sparse_mode(args: &[String]) -> &'static str {
    if args.iter().any(|a| a == "--no-cone") {
        "--no-cone"
    } else {
        "--cone"
    }
}

async fn add_sparse(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let shown = Shown::made(&core, &inv)?;
    let repo = repository(&core, &inv).await?;
    let prompt = "Sparse worktree of branch or revision";
    let (names, rev) = read_checkout(&core, &inv, &repo, prompt, Some("HEAD")).await?;
    let new_branch = commit_of(&repo, &rev, &inv.cancel).await?.is_none();
    let offered = sibling(&repo.paths().worktree, &rev);
    let dir = read_directory(&core, &inv, "Create worktree: ", &offered).await?;
    let base = if new_branch { "HEAD" } else { rev.as_str() };
    let mut dirs = read_directories(&core, &inv, &repo, base).await?;
    let mode = sparse_mode(&args_of(&core, &inv, MENU)?);
    if dirs.is_empty() && mode == "--no-cone" {
        dirs.extend(["/*".to_owned(), "!/*/".to_owned()]);
    }
    let path = git_directory(&repo, &dir)?;
    let commit = chosen_commit(&repo, base).await?;
    let mut add: Vec<OsString> = ["worktree", "add", "--no-checkout"].map(Into::into).into();
    if new_branch {
        add.extend([
            "-b".into(),
            rev.clone().into(),
            path.clone(),
            commit.clone().into(),
        ]);
    } else {
        add.extend([path.clone(), names.worktree_rev(&rev).into()]);
    }
    run_git(&core, &repo, WORKTREE, &add).await?;
    // `-C` keeps the sparse settings in the new worktree's `config.worktree`.
    let set = vec![
        "-C".into(),
        path.clone(),
        "sparse-checkout".into(),
        "set".into(),
        mode.into(),
    ];
    let set = ned_git::WriteOp::sparse_checkout(WORKTREE, set, &dirs);
    let made = async {
        crate::process_buffer::run(&core, &repo, crate::process_buffer::GitRun::Write(set)).await?;
        run_git(
            &core,
            &repo,
            WORKTREE,
            &["-C".into(), path.clone(), "checkout".into()],
        )
        .await
    }
    .await;
    if let Err(err) = made {
        let argv: [OsString; 4] = ["worktree".into(), "remove".into(), "--force".into(), path.clone()];
        let untouched = Plan::new("nothing was removed").also(holds_only(&core, &dir, path, &commit));
        if let Err(kept) = run_git_if(&core, &repo, WORKTREE, &argv, untouched).await {
            let stays = format!("{err}. The worktree is at {}. {kept}", path_label(&dir));
            return Err(CmdError::UserLiteral(stays.into()));
        }
        if new_branch {
            let plan = Plan::new("it was not deleted").free(&rev, &commit);
            if let Err(kept) = branch::force_delete(&core, &repo, &rev, plan).await {
                return Err(CmdError::UserLiteral(
                    format!("{err}. Branch {rev}: {kept}").into(),
                ));
            }
        }
        return Err(err);
    }
    show_status(&core, &inv, &repo, &dir, None, shown).await
}

/// Before the first checkout writes the index, `git worktree remove` sees every file
/// as deleted. It also overlooks ignored files.
fn holds_only(
    core: &AsyncCx,
    root: &Path,
    path: OsString,
    commit: &str,
) -> impl Fn(RepoHandle) -> BoxFuture<'static, CmdResult> + Send + Sync + 'static + use<> {
    let vfs = Arc::clone(&core.services().vfs);
    let root = root.to_owned();
    let commit = commit.to_owned();
    move |repo| {
        let root = root.clone();
        let (vfs, path, commit) = (Arc::clone(&vfs), path.clone(), commit.clone());
        Box::pin(async move {
            let temp = TempIndex::new(&repo);
            let index = compared(&repo, &temp, &path, &commit).await;
            temp.remove(&*vfs).await;
            let index = index?;
            crate::stash_cleanup::check_checkout(&repo, &*vfs, &root, &path, &index).await?;
            nothing_staged(&repo, &path, &commit).await
        })
    }
}

/// Staged changes may no longer be on disk. An empty index is valid before the first checkout.
async fn nothing_staged(repo: &RepoHandle, path: &OsStr, commit: &str) -> CmdResult {
    let read = async |args: &[&str]| {
        let argv: Vec<&OsStr> = [OsStr::new("-C"), path]
            .into_iter()
            .chain(args.iter().map(OsStr::new))
            .collect();
        read_git_bytes(repo, &argv).await
    };
    if read(&["rev-parse", "HEAD"]).await?.trim_ascii() != commit.as_bytes() {
        return Err(CmdError::user("Another commit is checked out there"));
    }
    if read(&["ls-files", "-z", "--cached"]).await?.is_empty() {
        return Ok(());
    }
    let staged = read(&[
        "diff",
        "--cached",
        "--name-only",
        "-z",
        "--no-renames",
        commit,
        "--",
    ])
    .await?;
    match nul_paths(&staged).first() {
        Some(file) => Err(CmdError::UserLiteral(
            format!("{} is staged", String::from_utf8_lossy(file)).into(),
        )),
        None => Ok(()),
    }
}

async fn compared(
    repo: &RepoHandle,
    temp: &TempIndex,
    path: &OsStr,
    commit: &str,
) -> Result<Bytes, CmdError> {
    plumb_there(repo, temp, path, &["read-tree", commit]).await?;
    let status = [
        "status",
        "--porcelain",
        "-z",
        "--untracked-files=all",
        "--ignored",
        "--no-renames",
    ];
    let listed = plumb_there(repo, temp, path, &status).await?;
    if let Some(row) = nul_paths(&listed)
        .into_iter()
        .find(|row| !row.starts_with(b" D "))
    {
        let file = String::from_utf8_lossy(row.get(3..).unwrap_or_default());
        return Err(CmdError::UserLiteral(format!("{file} is not from Git").into()));
    }
    plumb_there(repo, temp, path, &["ls-files", "--stage", "-z"]).await
}

async fn plumb_there(
    repo: &RepoHandle,
    temp: &TempIndex,
    path: &OsStr,
    args: &[&str],
) -> Result<Bytes, CmdError> {
    let index = crate::suffixes::git_path(&repo.paths().worktree, &temp.path)?;
    let argv: Vec<&OsStr> = [OsStr::new("-C"), path]
        .into_iter()
        .chain(args.iter().map(OsStr::new))
        .collect();
    let inv =
        GitInvocation::new(Classes::READ | Classes::READ_INDEX, argv).env("GIT_INDEX_FILE", Some(index));
    repo.run(inv, CancelToken::detached())
        .await
        .and_then(|out| out.complete_stdout(args.first().copied().unwrap_or("git")))
        .map_err(sections::git_error)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    let commands: [(&str, &str, AsyncRun); 12] = [
        (
            MENU,
            "Show the worktree menu for this repository, with actions for its registered worktrees.",
            |c, i, _| Box::pin(async move { menus::open(&c, &i, MENU).await }),
        ),
        (
            "git.worktree_list",
            "List the repository's worktrees with their branches, locks and stale entries.",
            |c, i, a| Box::pin(list(c, i, a)),
        ),
        (
            "git.worktree_lock",
            "Lock a linked worktree to protect it from moving, removal and pruning.",
            |c, i, _| Box::pin(lock(c, i, true)),
        ),
        ("git.worktree_unlock", "Unlock a linked worktree.", |c, i, _| {
            Box::pin(lock(c, i, false))
        }),
        (
            "git.worktree_repair",
            "Repair the links to a worktree at its current directory after a manual move.",
            |c, i, a| Box::pin(repair(c, i, a)),
        ),
        (
            "git.worktree_prune",
            "Remove stale administrative entries for missing worktrees after confirmation.",
            |c, i, a| Box::pin(prune(c, i, a)),
        ),
        (
            "git.worktree_checkout",
            "Check a branch or commit out in a new worktree. The revision defaults to the ref or commit at point.",
            |c, i, a| Box::pin(checkout(c, i, a)),
        ),
        (
            "git.worktree_branch",
            "Create a branch and check it out in a new worktree. The revision defaults to the ref or commit at point.",
            |c, i, a| Box::pin(branch(c, i, a)),
        ),
        (
            "git.worktree_move",
            "Move a worktree to another directory. The worktree defaults to the directory or checked-out \
             branch at point.",
            |c, i, a| Box::pin(move_worktree(c, i, a)),
        ),
        (
            "git.worktree_delete",
            "Delete a worktree other than the main one. The worktree defaults to the directory or checked-out \
             branch at point.",
            |c, i, a| Box::pin(delete(c, i, a)),
        ),
        (
            "git.worktree_status",
            "Show the status of a worktree. The directory or checked-out branch at point comes first.\n\n\
             Otherwise, \\<picker>\\[prompt.submit_input] on empty input visits the last other worktree \
             you used, or the current one if it is the only one.",
            |c, i, a| Box::pin(visit(c, i, a)),
        ),
        (
            "git.worktree_add_sparse",
            "Create a worktree that checks out only the directories read (sparse checkout). The revision \
             defaults to the ref or commit at point.",
            |c, i, a| Box::pin(add_sparse(c, i, a)),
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
    fn only_confirmed_missing_worktrees_leave_the_visit_list() {
        let locked = |path: &str| WorktreeInfo {
            path: path.into(),
            locked: Some(String::new()),
            ..WorktreeInfo::default()
        };
        let main = WorktreeInfo::default();
        let mut choices = vec![main.clone(), locked("offline"), locked("gone")];
        let checkouts = visit_checkouts(
            &mut choices,
            vec![
                Err(io::ErrorKind::PermissionDenied.into()),
                Err(io::ErrorKind::PermissionDenied.into()),
                Err(io::ErrorKind::NotFound.into()),
            ],
        );
        assert_eq!(choices, [main, locked("offline")]);
        assert!(checkouts.is_empty());
    }

    #[test]
    fn sparse_directory_patterns_retain_their_slashes_and_literal_commas() {
        let choices = ["one,two/".to_owned()];
        assert_eq!(
            directory_list("src/, one,two/, tools/", vec![], &choices),
            ["src/", "one,two/", "tools/"]
        );
        assert_eq!(
            directory_list("one,two/,lib/", vec![4..8, 9..13], &choices),
            ["one", "two/", "lib/"]
        );
        let choices = ["src/,tools/".to_owned(), ",docs/".to_owned()];
        assert_eq!(
            directory_list("src/,tools/,docs/", vec![0..4, 5..11], &choices),
            ["src/", "tools/", "docs/"]
        );
    }

    #[test]
    fn sparse_directory_completion_keeps_commas_in_a_name() {
        assert_eq!(
            directory_list("src/,a,b/", vec![0..4, 5..9], &[]),
            ["src/", "a,b/"]
        );
    }

    #[test]
    fn a_move_holds_both_save_turns_only_for_files_inside_the_checkout() {
        use ned_core::files::visit::find_noselect;

        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        h.fixture().write("linked/a", "before").unwrap();
        h.fixture().write("linked/late", "during\n").unwrap();
        h.fixture().write("linked/reused", "same").unwrap();
        h.fixture().write("replacement/reused", "same").unwrap();
        h.fixture().write("other/notes", "outside").unwrap();
        let from = h.path("linked");
        h.run("moving a checkout", |core| async move {
            let cancel = CancelToken::detached();
            let outside = from.join("../other/notes");
            let notes = find_noselect(&core, &outside, &cancel).await.unwrap();
            let alias = from.parent().unwrap().join("other/../linked/a");
            let file = find_noselect(&core, &alias, &cancel).await.unwrap();
            let vfs = &*core.services().vfs;
            let old = vfs.canonicalize(&from).await.unwrap();
            let new = resolved(vfs, &from.join("../new")).await.unwrap();
            let held = hold_visitors(&core, &old, &cancel).await.unwrap();
            assert_eq!(held.open.len(), 1);
            assert_eq!(held.open[0].buffer, file);
            assert_eq!(held.open[0].relative, Path::new("a"));
            let binding = held.open[0].binding.clone();
            let mut by_id = std::pin::pin!(save::write_turn(
                &core,
                &binding.path,
                binding.stat.as_ref(),
                &cancel
            ));
            assert!(futures_util::poll!(&mut by_id).is_pending());
            let late = find_noselect(&core, &old.join("late"), &cancel).await.unwrap();
            core.update(|cx| cx.edit(late).unwrap().insert(0, "edited ").unwrap())
                .unwrap();
            let mut queued = std::pin::pin!(save::save(&core, late, &cancel));
            assert!(futures_util::poll!(&mut queued).is_pending());
            vfs.rename(&old, &new).await.unwrap();
            let mut by_name = std::pin::pin!(save::write_turn(&core, &binding.path, None, &cancel));
            assert!(futures_util::poll!(&mut by_name).is_pending());
            vfs.rename(&old.with_file_name("replacement"), &old)
                .await
                .unwrap();
            let other = find_noselect(&core, &old.join("reused"), &cancel).await.unwrap();
            follow_move(&core, held, &old, &new).await.unwrap();
            queued.await.unwrap();
            assert_eq!(
                &vfs.read(&new.join("late")).await.unwrap()[..],
                b"edited during\n"
            );
            assert!(matches!(if_present(vfs.stat(&old.join("late")).await), Ok(None)));
            core.read(|r| {
                assert_eq!(r.editor().buffers.visiting(&new.join("a")), Some(file));
                assert_eq!(r.editor().buffers.visiting(&new.join("late")), Some(late));
                assert_eq!(r.editor().buffers.visiting(&old.join("reused")), Some(other));
                assert_eq!(r.editor().buffers.visiting(&outside), Some(notes));
            })
            .unwrap();
        })
        .expect("move completed");
    }

    #[expect(clippy::disallowed_methods, reason = "the test owns its Tokio runtime")]
    #[tokio::test]
    async fn a_branch_notice_keeps_the_checkout_stopped() {
        let stopped = CmdError::Stopped("worktree add stopped".into());
        let err = worktree_add_error(stopped, async { Some("Branch topic exists now".to_owned()) }).await;
        assert!(
            matches!(err, CmdError::Stopped(line) if &*line == "worktree add stopped. Branch topic exists now")
        );
    }
}
