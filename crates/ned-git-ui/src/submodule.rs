// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::collections::BTreeSet;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::StreamExt as _;
use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, Prio};
use ned_core::command::{ArgSpec, ArgValue, Args};
use ned_core::list::index::Visit;
use ned_core::mode::ModeDef;
use ned_core::prompt::{Asker, SHELL_MAP, ask_with_map};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::section::{SectionSpec, SectionWriter, section_at};
use ned_core::value::Value;
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Cx, Editor, Handler, Invocation};
use ned_git::parse::quoted_path::RepoPath;
use ned_git::parse::status_v2::{self, Change, Code, SubmoduleState};
use ned_git::repo::class::Classes;
use ned_git::{NetworkOp, RepoHandle, RepoSnapshot, Scopes};
use parking_lot::Mutex;
use tokio::sync::Notify;

use crate::AsyncRun;
use crate::menus::{args_of, choose, confirm, read_git, read_git_bytes, read_text, repository, run_git};
use crate::sections::{self, GitView};
use crate::status::{self, Sections};
use crate::{menus, refs, remote};

pub const MODULES_MODE: &str = "git-modules";

const MENU: &str = "git.submodule";

const FOREACH_HISTORY: &str = "git-submodule-foreach";

const MODULES: Classes = Classes::INDEX
    .union(Classes::WORKTREE)
    .union(Classes::REFS)
    .union(Classes::CONFIG);

/// `--all` is a menu switch only. Never pass it to Git.
const ALL: &str = "--all";

fn module_args(core: &AsyncCx, inv: &Invocation) -> Result<(bool, Vec<String>), CmdError> {
    let mut args = args_of(core, inv, MENU)?;
    let all = args.iter().any(|a| a == ALL);
    args.retain(|a| a != ALL);
    Ok((all, args))
}

async fn module_paths(
    core: &AsyncCx,
    repo: &RepoHandle,
    cancel: CancelToken,
) -> Result<Vec<String>, CmdError> {
    read_modules(core, repo, cancel, |_| Ok(())).await
}

/// Stream the fallback so a large `ls-files` listing cannot hit the output limit.
async fn read_modules(
    core: &AsyncCx,
    repo: &RepoHandle,
    cancel: CancelToken,
    mut found: impl FnMut(&[String]) -> CmdResult,
) -> Result<Vec<String>, CmdError> {
    if !ned_git::remote::is_remote(&repo.paths().worktree) {
        let index = repo.paths().git_dir.join("index");
        let paths = core
            .services()
            .cpu
            .run(Prio::Io, cancel.clone(), move |_| {
                ned_git::gix_reads::gitlinks(&index)
            })
            .await
            .map_err(|_| CmdError::Cancelled)?;
        if let Some(paths) = paths {
            found(&paths)?;
            return Ok(paths);
        }
    }
    let mut listing = crate::listing::Listing::new(repo, &["ls-files", "-z", "--stage"], 0, cancel);
    let mut paths = Vec::new();
    while let Some(records) = listing.next().await? {
        let first = paths.len();
        for path in records.iter().filter_map(|entry| gitlink(entry)) {
            // Conflicts have multiple index stages for the same path, possibly across batches.
            if paths.last() != Some(&path) {
                paths.push(path);
            }
        }
        if paths.len() > first {
            found(&paths[first..])?;
        }
    }
    Ok(paths)
}

fn gitlink(entry: &[u8]) -> Option<String> {
    let metadata = entry.strip_prefix(b"160000 ")?;
    let tab = metadata.iter().position(|b| *b == b'\t')?;
    Some(String::from_utf8_lossy(&metadata[tab + 1..]).into_owned())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Suits {
    Any,
    Populated,
    Unpopulated,
    Registered,
}

/// First rows for the Modules buffer while the index listing runs.
async fn initial_paths(core: &AsyncCx, repo: &RepoHandle) -> Vec<String> {
    let mut paths = match &repo.snapshot().modules {
        Some(rows) => rows.iter().map(|row| row.path.clone()).collect(),
        None => {
            let file = repo.paths().worktree.join(".gitmodules");
            let bytes = core.services().vfs.read(&file).await.unwrap_or_default();
            ned_git::gix_reads::gitmodules_paths(&String::from_utf8_lossy(&bytes))
        }
    };
    paths.sort_unstable();
    paths
}

async fn suitable(
    core: &AsyncCx,
    repo: &RepoHandle,
    paths: Vec<String>,
    suits: Suits,
) -> Result<Vec<String>, CmdError> {
    if suits == Suits::Any || paths.is_empty() {
        return Ok(paths);
    }
    if suits == Suits::Registered {
        let registered = menus::registered_modules(repo).await?;
        return Ok(paths.into_iter().filter(|p| registered.contains(p)).collect());
    }
    let top = &repo.paths().worktree;
    let gits = paths.iter().map(|p| top.join(p).join(".git")).collect();
    let vfs = Arc::clone(&core.services().vfs);
    let stats = vfs
        .stat_many_checked(gits)
        .await
        .map_err(|e| CmdError::user(e.to_string()))?;
    if stats.len() != paths.len() {
        return Err(CmdError::user("Incomplete submodule metadata"));
    }
    let mut selected = Vec::new();
    for (path, stat) in paths.into_iter().zip(stats) {
        let present = ned_platform::fs::if_present(stat)
            .map_err(|err| CmdError::user(format!("Cannot check submodule {path}: {err}")))?;
        if present.is_some() == (suits == Suits::Populated) {
            selected.push(path);
        }
    }
    Ok(selected)
}

async fn modules_for(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    verb: &str,
    suits: Suits,
    all: bool,
) -> Result<Vec<String>, CmdError> {
    if all {
        let candidates = suitable(
            core,
            repo,
            module_paths(core, repo, inv.cancel.clone()).await?,
            suits,
        )
        .await?;
        if candidates.is_empty() {
            return Err(CmdError::user(format!(
                "No suitable modules to {}",
                verb.to_lowercase()
            )));
        }
        let n = candidates.len();
        let question = format!("{verb} {n} module{}? ", if n == 1 { "" } else { "s" });
        if !confirm(core, inv, &question).await? {
            return Err(CmdError::user("Abort"));
        }
        return Ok(candidates);
    }
    let point = crate::point::AtPoint::read(core, inv)?;
    let region = core.read(|r| modules_in_region(r.editor(), inv))?;
    if !region.is_empty() {
        let modules = suitable(core, repo, region, suits).await?;
        if modules.is_empty() {
            return Err(CmdError::user(format!(
                "No suitable modules to {} at point",
                verb.to_lowercase()
            )));
        }
        return Ok(modules);
    }
    let candidates = suitable(
        core,
        repo,
        module_paths(core, repo, inv.cancel.clone()).await?,
        suits,
    )
    .await?;
    if candidates.is_empty() {
        return Err(CmdError::user(format!(
            "No suitable modules to {}",
            verb.to_lowercase()
        )));
    }
    let default = point
        .module
        .as_deref()
        .filter(|m| candidates.iter().any(|c| c == m))
        .or_else(|| candidates.first().map(String::as_str));
    let module = choose(core, inv, &format!("{verb} module"), &candidates, default, true).await?;
    Ok(vec![module])
}

fn modules_in_region(ed: &Editor, inv: &Invocation) -> Vec<String> {
    let Some((b, region)) = crate::suffixes::active_region(ed, inv) else {
        return Vec::new();
    };
    let Some(buffer) = ed.buffers.get(b) else {
        return Vec::new();
    };
    let text = buffer.text();
    let (first, last) = crate::suffixes::region_lines(text, &region);
    let mut modules: Vec<String> = (first..=last)
        .filter_map(|line| {
            let (_, section) = section_at(ed, inv.buffer, text.line_range(line).start)?;
            match (&*section.ty, section.value) {
                ("module", Value::Str(path)) => Some(path.to_string()),
                _ => None,
            }
        })
        .collect();
    modules.dedup();
    modules
}

/// Transfers have their own network lane. Git still needs to refresh the superproject's gitlinks.
pub(crate) async fn transfer(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    args: Vec<String>,
) -> CmdResult {
    let op = NetworkOp::raw(
        "",
        MODULES | Classes::SUBMODULES,
        args.into_iter().map(Into::into).collect(),
    );
    remote::network(core, inv, repo, op).await
}

/// Submodule porcelain has no pathspec file option. Split only between complete module names.
async fn submodule(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    args: &[String],
    modules: &[String],
) -> CmdResult {
    let update = args.first().is_some_and(|a| a == "update");
    for batch in ned_git::ops::path_batches(modules) {
        let mut argv = vec!["submodule".to_owned()];
        argv.extend(args.iter().cloned());
        argv.push("--".to_owned());
        argv.extend_from_slice(batch);
        if update {
            transfer(core, inv, repo, argv).await?;
        } else {
            run_git(core, repo, MODULES, &argv).await?;
        }
    }
    Ok(())
}

fn module_name(url: &str) -> &str {
    url.trim_end_matches(['/', '\\'])
        .rsplit(['/', ':', '\\'])
        .next()
        .unwrap_or("")
        .trim_end_matches(".git")
}

async fn add(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let url = read_text(&core, &inv, "Add submodule (remote url): ", "", None).await?;
    let url = url.trim().to_owned();
    if url.is_empty() {
        return Err(CmdError::user("No url given"));
    }
    let guess = module_name(&url);
    let path = read_text(&core, &inv, "Add submodule at path: ", guess, None).await?;
    let path = path.trim().to_owned();
    let mut args = vec!["add".to_owned(), "--progress".to_owned()];
    args.extend(args_of(&core, &inv, MENU)?);
    args.extend(["--".to_owned(), url, path.clone()]);
    let mut argv = vec!["submodule".to_owned()];
    argv.extend(args);
    transfer(&core, &inv, &repo, argv).await?;
    run_git(
        &core,
        &repo,
        MODULES,
        &["submodule", "absorbgitdirs", "--", &path],
    )
    .await
    .map(drop)
}

struct Action {
    verb: &'static str,
    args: &'static [&'static str],
    suits: Suits,
}

const REGISTER: Action = Action {
    verb: "Register",
    args: &["init"],
    suits: Suits::Any,
};
const POPULATE: Action = Action {
    verb: "Populate",
    args: &["update", "--init", "--progress"],
    suits: Suits::Unpopulated,
};
const UPDATE: Action = Action {
    verb: "Update",
    args: &["update", "--progress"],
    suits: Suits::Populated,
};
const SYNCHRONIZE: Action = Action {
    verb: "Synchronize",
    args: &["sync"],
    suits: Suits::Registered,
};
const UNPOPULATE: Action = Action {
    verb: "Unpopulate",
    args: &["deinit"],
    suits: Suits::Populated,
};

async fn act(core: AsyncCx, inv: Invocation, action: &Action) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let (all, flags) = module_args(&core, &inv)?;
    let modules = modules_for(&core, &inv, &repo, action.verb, action.suits, all).await?;
    let mut args: Vec<String> = action.args.iter().map(|a| (*a).to_owned()).collect();
    args.extend(flags);
    let result = submodule(&core, &inv, &repo, &args, &modules).await;
    if action.args == UNPOPULATE.args {
        check_removal(&core, &repo, &modules, result).await
    } else {
        result
    }
}

#[derive(PartialEq, Eq)]
enum Edits {
    Clean,
    Stashable,
    OutsideStash,
}

/// Collect gitlinks and flagged files in one streaming pass over this checkout's index.
async fn module_index(
    repo: &RepoHandle,
    dir: &str,
    cancel: CancelToken,
) -> Result<(Vec<String>, BTreeSet<RepoPath>), CmdError> {
    let args = ["-C", dir, "--git-dir=.git", "ls-files", "-v", "--stage", "-z"];
    let mut listing = crate::listing::Listing::new(repo, &args, 0, cancel);
    let mut children = Vec::new();
    let mut skipped = BTreeSet::new();
    while let Some(rows) = listing.next().await? {
        for row in rows {
            let [tag, b' ', entry @ ..] = row.as_slice() else {
                return Err(CmdError::user("Invalid git index entry"));
            };
            if let Some(child) = gitlink(entry) {
                children.push(format!("{dir}/{child}"));
            } else if crate::gitignore::skipped_tag(char::from(*tag)) {
                let (path, _) = ned_git::repo::staged_entry(entry)
                    .ok_or_else(|| CmdError::user("Invalid git index entry"))?;
                skipped.insert(path);
            }
        }
    }
    Ok((children, skipped))
}

/// A parent stash stores neither a child's worktree nor files hidden by index flags.
/// Walk populated gitlinks even when the parent's status doesn't mention them.
async fn module_edits(
    core: &AsyncCx,
    repo: &RepoHandle,
    module: &str,
    cancel: &CancelToken,
) -> Result<Edits, CmdError> {
    let mut pending = vec![module.to_owned()];
    let mut edits = Edits::Clean;
    while let Some(dir) = pending.pop() {
        let args = [
            "-C",
            &dir,
            "--git-dir=.git",
            "status",
            "--porcelain=v2",
            "-z",
            "--untracked-files=normal",
            "--ignore-submodules=dirty",
        ];
        let (out, (children, skipped)) = futures_util::try_join!(
            menus::read_git_bytes_with_cancel(repo, &args, cancel.clone()),
            module_index(repo, &dir, cancel.clone())
        )?;
        let status = status_v2::parse(&out).map_err(sections::git_error)?;
        for entry in status.entries {
            // The child commit survives in its Git directory. A staged gitlink is a parent edit.
            if let Change::Tracked {
                index: Code::Unmodified,
                worktree: Code::Modified,
                submodule: Some(s),
                ..
            } = entry.change
                && s.commit_changed
                && !s.modified
                && !s.untracked
            {
                continue;
            }
            if dir != module {
                return Ok(Edits::OutsideStash);
            }
            edits = Edits::Stashable;
        }
        if !skipped.is_empty() {
            let checkout = sections::repo(core, &repo.paths().worktree.join(&dir)).await?;
            if crate::safety::has_skipped_edits(&checkout, &*core.services().vfs, skipped).await? {
                return Ok(Edits::OutsideStash);
            }
        }
        pending.extend(suitable(core, repo, children, Suits::Populated).await?);
    }
    Ok(edits)
}

async fn dirty_modules(
    core: &AsyncCx,
    repo: &RepoHandle,
    modules: &[String],
    cancel: &CancelToken,
) -> Result<Vec<String>, CmdError> {
    let populated = suitable(core, repo, modules.to_vec(), Suits::Populated).await?;
    let mut checks = futures_util::stream::iter(populated)
        .map(|module| async move {
            let edits = module_edits(core, repo, &module, cancel).await?;
            Ok::<_, CmdError>((edits != Edits::Clean).then_some(module))
        })
        .buffered(4);
    let mut dirty = Vec::new();
    while let Some(result) = checks.next().await {
        dirty.extend(result?);
    }
    Ok(dirty)
}

/// Even with `--force`, remove dirty modules only after stashing their changes.
async fn spare_dirty(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    modules: Vec<String>,
    force: bool,
) -> Result<Vec<String>, CmdError> {
    let mut dirty = dirty_modules(core, repo, &modules, &inv.cancel).await?;
    if dirty.is_empty() {
        return Ok(modules);
    }
    let backup = force && {
        let question = match dirty.as_slice() {
            [one] => format!("Remove dirty module {one}? "),
            several => format!("Remove {} dirty modules? ", several.len()),
        };
        confirm(core, inv, &question).await?
    };
    if backup {
        for module in std::mem::take(&mut dirty) {
            match module_edits(core, repo, &module, &inv.cancel).await? {
                Edits::Clean => continue,
                Edits::OutsideStash => {
                    dirty.push(module);
                    continue;
                }
                Edits::Stashable => {}
            }
            let stash = [
                "-C",
                &module,
                "--git-dir=.git",
                "stash",
                "push",
                "--include-untracked",
                "-m",
                "backup before removal of this module",
            ];
            run_git(core, repo, MODULES, &stash).await?;
        }
    }
    if force {
        // Keep declined modules even if they became clean, and check siblings saved during the prompt.
        let remaining: Vec<_> = modules.iter().filter(|m| !dirty.contains(m)).cloned().collect();
        dirty.extend(dirty_modules(core, repo, &remaining, &inv.cancel).await?);
        if dirty.is_empty() {
            return Ok(modules);
        }
    }
    let message = match dirty.as_slice() {
        [one] => format!("Omitting module {one}, it has uncommitted changes"),
        several => format!(
            "Omitting {} modules with uncommitted changes: {}",
            several.len(),
            several.join(", ")
        ),
    };
    core.update(|cx| cx.editor().message(message))?;
    Ok(modules.into_iter().filter(|m| !dirty.contains(m)).collect())
}

async fn remove(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let (asked, force) = module_args(&core, &inv)?;
    let modules = modules_for(&core, &inv, &repo, "Remove", Suits::Any, asked).await?;
    // With `--all` the modules were asked about once already, by their number.
    if !asked && !confirm(&core, &inv, &format!("Remove module {}? ", modules.join(", "))).await? {
        return Err(CmdError::user("Abort"));
    }
    let modules = spare_dirty(&core, &inv, &repo, modules, !force.is_empty()).await?;
    if modules.is_empty() {
        return Ok(());
    }
    let result = async {
        // Move the module's Git directory out of the checkout so its backup stash survives removal.
        submodule(&core, &inv, &repo, &["absorbgitdirs".to_owned()], &modules).await?;
        let mut deinit = vec!["deinit".to_owned()];
        deinit.extend(force.iter().cloned());
        submodule(&core, &inv, &repo, &deinit, &modules).await
    }
    .await;
    check_removal(&core, &repo, &modules, result).await?;
    let mut rm = vec!["rm"];
    rm.extend(force.iter().map(String::as_str));
    let paths: Vec<_> = modules.iter().map(|p| RepoPath::from(p.as_str())).collect();
    let op = ned_git::WriteOp::on_paths(MODULES, &rm, &paths);
    if let Err(err) = crate::process_buffer::run(&core, &repo, crate::process_buffer::GitRun::Write(op)).await
    {
        return check_removal(&core, &repo, &modules, Err(err)).await;
    }
    Ok(())
}

enum Checkout {
    Empty,
    Populated,
    Residual,
    Unreadable(std::io::Error),
}

/// Git can warn and exit successfully after removing only part of a checkout,
/// including its .git marker. Do not run rm until every directory is empty.
async fn check_removal(
    core: &AsyncCx,
    repo: &RepoHandle,
    modules: &[String],
    result: CmdResult,
) -> CmdResult {
    let vfs = &core.services().vfs;
    let top = &repo.paths().worktree;
    let checkouts = futures_util::stream::iter(modules)
        .map(|path| async move {
            match ned_platform::fs::if_present(vfs.list_dir(&top.join(path)).await) {
                Ok(None) => Checkout::Empty,
                Ok(Some(entries)) if entries.is_empty() => Checkout::Empty,
                Ok(Some(entries)) if entries.iter().any(|entry| entry.name == ".git") => Checkout::Populated,
                Ok(Some(_)) => Checkout::Residual,
                Err(err) => Checkout::Unreadable(err),
            }
        })
        .buffered(4)
        .collect::<Vec<_>>()
        .await;
    if result.is_ok() && checkouts.iter().all(|state| matches!(state, Checkout::Empty)) {
        return Ok(());
    }
    let reason = result
        .err()
        .map_or_else(|| "Incomplete submodule deinit".to_owned(), |e| e.to_string());
    let tracked = module_paths(core, repo, CancelToken::detached()).await.ok();
    let state = removal_state(modules, tracked.as_deref(), &checkouts);
    Err(CmdError::user(format!("{reason}. {state}")))
}

fn removal_state(modules: &[String], tracked: Option<&[String]>, checkouts: &[Checkout]) -> String {
    modules
        .iter()
        .zip(checkouts)
        .map(|(path, checkout)| {
            let state = match (checkout, tracked.map(|paths| paths.contains(path))) {
                (Checkout::Empty, Some(false)) => "removed",
                (Checkout::Empty, Some(true)) => "unpopulated, still tracked",
                (Checkout::Empty, None) => "unpopulated, index unknown",
                (Checkout::Populated, Some(false)) => "untracked, still checked out",
                (Checkout::Populated, _) => "still checked out",
                (Checkout::Residual, Some(true)) => "files remain, still tracked",
                (Checkout::Residual, Some(false)) => "files remain, untracked",
                (Checkout::Residual, None) => "files remain, index unknown",
                (Checkout::Unreadable(err), _) => return format!("{path} (cannot inspect: {err})"),
            };
            format!("{path} ({state})")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

async fn update_all(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let (_, flags) = module_args(&core, &inv)?;
    let mut args: Vec<String> = ["submodule", "update", "--init", "--recursive"]
        .map(str::to_owned)
        .into();
    args.extend(flags.into_iter().filter(|a| a != "--recursive"));
    args.push("--progress".to_owned());
    transfer(&core, &inv, &repo, args).await
}

/// Git passes a single command to the module's shell and executes multiple words directly.
pub(crate) fn foreach_args(recursive: bool, command: &[&str]) -> Vec<String> {
    let mut args = vec!["submodule".to_owned(), "foreach".to_owned()];
    if recursive {
        args.push("--recursive".to_owned());
    }
    args.extend(command.iter().map(|s| (*s).to_owned()));
    args
}

async fn foreach(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let recursive = args_of(&core, &inv, MENU)?.iter().any(|a| a == "--recursive");
    let prompt = if recursive {
        "git submodule foreach --recursive "
    } else {
        "git submodule foreach "
    };
    let spec = ArgSpec::Text {
        prompt: Arc::from(prompt),
        history: Some(Arc::from(FOREACH_HISTORY)),
        initial: ned_core::command::Initial::Empty,
    };
    let line = match ask_with_map(&core, Asker::of(&inv), &spec, None, SHELL_MAP).await? {
        ArgValue::Text(text) => text.to_string(),
        _ => String::new(),
    };
    if line.trim().is_empty() {
        return Err(CmdError::user("No command given"));
    }
    let args = foreach_args(recursive, &[&line])
        .into_iter()
        .map(Into::into)
        .collect();
    // The superproject can still accept writes while the command runs in its modules.
    let ran = remote::network(&core, &inv, &repo, NetworkOp::foreach(args)).await;
    repo.refresh(Scopes::STATUS | Scopes::UNSTAGED | Scopes::STAGED);
    ran
}

fn module_state(state: Option<&SubmoduleState>) -> String {
    let Some(state) = state else {
        return String::new();
    };
    let parts: Vec<&str> = [
        (state.commit_changed, "new commits"),
        (state.modified, "modified content"),
        (state.untracked, "untracked content"),
    ]
    .into_iter()
    .filter_map(|(on, what)| on.then_some(what))
    .collect();
    parts.join(", ")
}

pub(crate) fn modules_section(s: &Sections, w: &mut SectionWriter, snapshot: &Arc<RepoSnapshot>) {
    let Some(modules) = snapshot.modules.as_ref().filter(|m| !m.is_empty()) else {
        return;
    };
    let width = modules.iter().map(|m| m.path.chars().count()).max().unwrap_or(0);
    let faces = s.faces();
    w.section_with(SectionSpec::new("modules", "").hidden(true), |w| {
        sections::counted_heading(w, faces, "Modules", modules.len());
        for module in modules.iter() {
            let path = &module.path;
            w.section_with(SectionSpec::new("module", path), |w| {
                w.insert(&format!("{path:<width$}"), Some(faces.file_heading));
                w.heading(
                    &format!("  {}", module_state(module.state.as_ref())),
                    Some(faces.dimmed),
                );
            });
        }
        w.line("", None);
    });
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ModuleRow {
    path: String,
    /// Only reusable while the checkout's refs still give the same details.
    stamp: Option<ModuleStamp>,
    version: String,
    branch: String,
    behind_ahead: Option<(u32, u32)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ModuleStamp {
    Local(u64),
    Host(ned_platform::fs::Bytes),
}

async fn module_stamp(core: &AsyncCx, dir: std::path::PathBuf) -> Option<ModuleStamp> {
    if ned_git::remote::is_remote(&dir) {
        return ned_git::remote::module_stamp(&dir).await.map(ModuleStamp::Host);
    }
    core.services()
        .cpu
        .run(Prio::Io, CancelToken::detached(), move |_| {
            ned_git::gix_reads::module_digest(&dir).map(ModuleStamp::Local)
        })
        .await
        .ok()?
}

#[derive(Default)]
struct ModuleList {
    rows: Mutex<ModuleRows>,
    wake: Arc<Notify>,
}

#[derive(Default)]
struct ModuleRows {
    verified: Option<Arc<Vec<ModuleRow>>>,
    /// Stream the first listing. Replace `verified` only after a full refresh.
    pending: Option<Arc<Vec<ModuleRow>>>,
    error: Option<String>,
}

impl ModuleRows {
    fn shown(&self) -> Option<Arc<Vec<ModuleRow>>> {
        self.verified.clone().or_else(|| self.pending.clone())
    }

    fn refresh(&mut self, done: Result<(), CmdError>) {
        let pending = self.pending.take();
        match done {
            Ok(()) => {
                self.verified = Some(pending.unwrap_or_default());
                self.error = None;
            }
            Err(err) => self.error = Some(err.to_string()),
        }
    }
}

impl ModuleList {
    fn append_paths(&self, names: &[String], first: bool) {
        let mut state = self.rows.lock();
        if first {
            state.pending = None;
        }
        let rows = state.pending.get_or_insert_default();
        Arc::make_mut(rows).extend(names.iter().map(|path| ModuleRow {
            path: path.clone(),
            ..Default::default()
        }));
    }

    fn put_detail(&self, index: usize, row: ModuleRow) {
        if let Some(rows) = self.rows.lock().pending.as_mut() {
            Arc::make_mut(rows)[index] = row;
        }
    }
}

/// Exclude worktree changes from status. Only the branch and upstream counts matter.
async fn module_row(
    core: &AsyncCx,
    repo: &RepoHandle,
    path: String,
    previous: Option<&ModuleRow>,
) -> Result<ModuleRow, CmdError> {
    let dir = repo.paths().worktree.join(&path);
    let populated = ned_platform::fs::if_present(core.services().vfs.stat(&dir.join(".git")).await)
        .map_err(|err| CmdError::user(format!("Cannot check submodule {path}: {err}")))?;
    if populated.is_none() {
        return Ok(ModuleRow {
            path,
            ..ModuleRow::default()
        });
    }
    let stamp = module_stamp(core, dir).await;
    if let Some(row) = previous
        && stamp.is_some()
        && stamp == row.stamp
    {
        return Ok(row.clone());
    }
    let describe = ["-C", &path, "describe", "--tags", "--always"];
    let status = [
        "-C",
        &path,
        "status",
        "--porcelain=v2",
        "--branch",
        "-z",
        "-uno",
        "--",
        ".git",
    ];
    let (version, status) =
        futures_util::future::join(read_git(repo, &describe), read_git_bytes(repo, &status)).await;
    let branch = ned_git::parse::status_v2::parse(&status?)
        .map_err(sections::git_error)?
        .branch;
    Ok(ModuleRow {
        path,
        stamp,
        version: if branch.oid.is_some() {
            version?.trim().to_owned()
        } else {
            String::new()
        },
        branch: branch.head.unwrap_or_default(),
        behind_ahead: branch.ahead_behind.map(|(ahead, behind)| (behind, ahead)),
    })
}

/// Fetch visible rows first without changing the order of the listing.
async fn module_rows(
    core: &AsyncCx,
    repo: &RepoHandle,
    b: BufferId,
    list: &ModuleList,
) -> Result<(), CmdError> {
    let verified = list.rows.lock().verified.clone();
    let streaming = verified.is_none();
    let render = || -> CmdResult {
        if streaming {
            core.update(|cx| sections::request_render(cx.editor(), b))?;
        }
        Ok(())
    };
    let mut first = true;
    let paths = read_modules(core, repo, CancelToken::detached(), |paths| {
        list.append_paths(paths, std::mem::take(&mut first));
        render()
    })
    .await?;
    if first {
        list.append_paths(&[], true);
    }
    let visible = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(b);
        let mut names = std::collections::HashSet::new();
        for view in ed.views.values().filter(|view| view.buffer == b) {
            for range in &view.shown {
                if let Some((_, section)) = section_at(ed, b, range.start)
                    && section.ty.as_ref() == "module"
                    && let Value::Str(name) = section.value
                {
                    names.insert(name);
                }
            }
        }
        names
    })?;
    let mut ordered: Vec<_> = paths.into_iter().enumerate().collect();
    ordered.sort_by_key(|(_, path)| !visible.contains(path.as_str()));
    let mut details = futures_util::stream::iter(ordered)
        .map(|(i, path)| {
            let previous = verified.as_ref().and_then(|rows| {
                let at = rows.binary_search_by(|row| row.path.cmp(&path)).ok()?;
                rows.get(at)
            });
            async move { Ok::<_, CmdError>((i, module_row(core, repo, path, previous).await?)) }
        })
        .buffer_unordered(4);
    while let Some((i, row)) = details.next().await.transpose()? {
        list.put_detail(i, row);
        render()?;
    }
    Ok(())
}

struct ModuleView {
    refresh_key: String,
    sections: Sections,
    list: Arc<ModuleList>,
}

impl GitView for ModuleView {
    fn mode(&self) -> &str {
        MODULES_MODE
    }

    fn scopes(&self) -> Scopes {
        MODULE_SCOPES
    }

    fn query_error(&self) -> Option<Arc<str>> {
        self.list.rows.lock().error.as_deref().map(Arc::from)
    }

    fn build(
        &self,
        _repo: &RepoHandle,
        snapshot: &Arc<RepoSnapshot>,
        w: &mut SectionWriter,
    ) -> Result<(), CmdError> {
        let faces = self.sections.faces();
        self.sections.error(w, snapshot);
        let state = self.list.rows.lock();
        if let Some(error) = &state.error {
            w.line(
                &format!(
                    "Could not refresh modules: {error}. {} to retry.",
                    self.refresh_key
                ),
                Some(faces.warning),
            );
        }
        let Some(rows) = state.shown() else {
            return Ok(());
        };
        if rows.is_empty() {
            if state.error.is_none() {
                w.line("No modules", Some(faces.dimmed));
            }
            return Ok(());
        }
        drop(state);
        let width = rows
            .iter()
            .map(|r| r.path.chars().count())
            .max()
            .unwrap_or(4)
            .max(4);
        let version = rows
            .iter()
            .map(|r| r.version.chars().count())
            .max()
            .unwrap_or(7)
            .max(7);
        let branch = rows
            .iter()
            .map(|r| r.branch.chars().count())
            .max()
            .unwrap_or(6)
            .max(6);
        w.line(
            &format!(
                "{:<width$}  {:<version$}  {:<branch$}  B<U  B>U",
                "Path", "Version", "Branch"
            ),
            Some(faces.heading),
        );
        for row in rows.iter() {
            w.section_with(SectionSpec::new("module", &row.path), |w| {
                let (behind, ahead) = row.behind_ahead.map_or((String::new(), String::new()), |(b, a)| {
                    (b.to_string(), a.to_string())
                });
                w.insert(&format!("{:<width$}  ", row.path), Some(faces.file_heading));
                w.insert(&format!("{:<version$}  ", row.version), Some(faces.tag));
                w.insert(&format!("{:<branch$}  ", row.branch), Some(faces.branch_local));
                w.heading(&format!("{behind:>3}  {ahead:>3}"), None);
            });
        }
        Ok(())
    }
}

/// A save in the superproject does not change the recorded gitlinks or branches.
const MODULE_SCOPES: Scopes = Scopes::HEAD.union(Scopes::REFS).union(Scopes::STAGED);

fn follow_modules(cx: &mut Cx<'_>, b: BufferId, repo: RepoHandle, list: Arc<ModuleList>) {
    refs::follow_listing(
        cx,
        b,
        repo,
        MODULE_SCOPES,
        Arc::clone(&list.wake),
        async move |core, repo| {
            let done = module_rows(core, repo, b, &list).await;
            if let Err(err) = &done {
                let _ = core.update(|cx| cx.editor().message(format!("Cannot read submodules: {err}")));
            }
            list.rows.lock().refresh(done);
        },
    );
}

async fn list_modules(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let paths = initial_paths(&core, &repo).await;
    core.update(|cx| {
        if let Some(b) = sections::find_view(cx.editor(), &repo, MODULES_MODE) {
            if let Some(list) = cx
                .editor()
                .buffers
                .get(b)
                .and_then(|buf| buf.ext.get::<Arc<ModuleList>>())
            {
                list.wake.notify_one();
            }
            return sections::show_other(cx, b, true).map(drop);
        }
        let list = Arc::new(ModuleList::default());
        list.append_paths(&paths, true);
        let refresh_key = ned_core::keymap::describe::KeyNames::new(cx.editor(), inv.buffer)
            .key_in(sections::MODE_MAP, "git.refresh");
        let view = ModuleView {
            refresh_key,
            sections: Sections::new(cx.editor(), &repo)?,
            list: Arc::clone(&list),
        };
        let name = format!("modules: {}", status::repo_name(&repo));
        let mut w = SectionWriter::new();
        view.build(&repo, &repo.snapshot().for_display(), &mut w)?;
        let b = sections::view_buffer(cx, &repo, &name, Arc::new(view))?;
        ned_core::section::render_inline(cx, b, w.finish()).map_err(|_| CmdError::Cancelled)?;
        if let Some(buffer) = cx.editor().buffers.get_mut(b) {
            buffer.ext.insert(Arc::clone(&list));
        }
        follow_modules(cx, b, repo.clone(), list);
        sections::show_other(cx, b, true)?;
        sections::place_initial(cx.editor(), b);
        Ok(())
    })?
}

fn visit_module(core: AsyncCx, b: BufferId, how: Visit) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let found = core.update(|cx| {
            let ed = cx.editor();
            ed.flush(b);
            let view = ned_core::list::target::selected_window(ed).and_then(|v| ed.views.get(v))?;
            let (_, section) = section_at(ed, b, view.sels.primary().head)?;
            let top = sections::repo_of(ed, b)?.paths().worktree.clone();
            match section.value {
                Value::Str(path) => Some(top.join(&*path)),
                _ => None,
            }
        })?;
        let path = found.ok_or_else(|| CmdError::user("No module here"))?;
        let vfs = Arc::clone(&core.services().vfs);
        if vfs.stat(&path.join(".git")).await.is_err() {
            return Err(CmdError::user(
                "The module is not checked out (populate it with ' p)",
            ));
        }
        let repo = sections::repo(&core, &path).await?;
        status::visit_status(core, repo, true, |_| Some(how))
            .await
            .map(drop)
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let commands: [(&str, &str, AsyncRun); 9] = [
        (
            "git.submodule_add",
            "Add a submodule from a URL at a path.",
            |c, i, a| Box::pin(add(c, i, a)),
        ),
        (
            "git.submodule_register",
            "Register a submodule's URL in the configuration (submodule init). The module prompt defaults to \
             the submodule at point.",
            |c, i, _| Box::pin(act(c, i, &REGISTER)),
        ),
        (
            "git.submodule_populate",
            "Check out a submodule's work tree (submodule update --init). The module prompt defaults to the \
             submodule at point.",
            |c, i, _| Box::pin(act(c, i, &POPULATE)),
        ),
        (
            "git.submodule_update",
            "Update a submodule to the commit the superproject records. The module prompt defaults to the \
             submodule at point.",
            |c, i, _| Box::pin(act(c, i, &UPDATE)),
        ),
        (
            "git.submodule_synchronize",
            "Copy a submodule's URL from .gitmodules to its configuration. The module prompt defaults to the \
             submodule at point.",
            |c, i, _| Box::pin(act(c, i, &SYNCHRONIZE)),
        ),
        (
            "git.submodule_unpopulate",
            "Remove a submodule's work tree, keeping its git directory. The module prompt defaults to the \
             submodule at point.",
            |c, i, _| Box::pin(act(c, i, &UNPOPULATE)),
        ),
        (
            "git.submodule_remove",
            "Remove a submodule from the superproject. The module prompt defaults to the submodule at point.",
            |c, i, a| Box::pin(remove(c, i, a)),
        ),
        (
            "git.submodule_update_all",
            "Initialize and update every submodule recursively with the menu's switches.",
            |c, i, a| Box::pin(update_all(c, i, a)),
        ),
        (
            "git.submodule_foreach",
            "Run a shell command in each submodule (git submodule foreach).",
            |c, i, a| Box::pin(foreach(c, i, a)),
        ),
    ];
    for (name, doc, run) in commands {
        reg.command(CommandDef::anywhere(name, doc, Handler::Async(run)))?;
    }
    reg.command(CommandDef::anywhere(
        "git.submodule_list",
        "List the modules with their versions, branches and upstream counts.",
        Handler::Async((|c, i, a| Box::pin(list_modules(c, i, a))) as AsyncRun),
    ))?;
    let git = ned_core::mode::named(reg.editor(), sections::GIT_MODE)
        .ok_or_else(|| RegisterError::Invalid(Arc::from("the git-page mode is not defined")))?;
    let owner = reg.unit();
    reg.mode(ModeDef {
        lighter: Some(Arc::from("Modules")),
        ..sections::mode_def(MODULES_MODE, git, owner, "A repository's modules.")
    })?;
    sections::define_visitor(
        reg,
        "module",
        Rc::new(|core, b, _value, how| visit_module(core, b, how)),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_words_split_as_the_shell_does() {
        use crate::menus::shell_words;

        assert_eq!(
            shell_words("git rev-parse HEAD"),
            Some(vec!["git".into(), "rev-parse".into(), "HEAD".into()])
        );
        assert_eq!(
            shell_words("echo 'a  b' \"c d\" e\\ f"),
            Some(vec!["echo".into(), "a  b".into(), "c d".into(), "e f".into()])
        );
        assert_eq!(shell_words("'echo $sm_path'"), Some(vec!["echo $sm_path".into()]));
        assert_eq!(shell_words("git log | head"), None);
        assert_eq!(shell_words("echo $name"), None);
        assert_eq!(shell_words("echo \"$name\""), None);
        assert_eq!(shell_words("'unclosed"), None);
        let words = |line: &str| shell_words(line).map(|w| w.join(" "));
        assert_eq!(
            words("reset --soft HEAD~1").as_deref(),
            Some("reset --soft HEAD~1")
        );
        assert_eq!(words("log --grep=a#b").as_deref(), Some("log --grep=a#b"));
        assert_eq!(
            words("show stash@{0} HEAD@{1}").as_deref(),
            Some("show stash@{0} HEAD@{1}")
        );
        assert_eq!(
            words("'~' \"#\"").as_deref(),
            Some("~ #"),
            "quoted, they are plain text"
        );
        assert_eq!(shell_words("log ~/x"), None, "a tilde that starts a word expands");
        assert_eq!(
            shell_words("status # a comment"),
            None,
            "a hash that starts a word is a comment"
        );
        assert_eq!(
            shell_words("add {a,b}.txt"),
            None,
            "braces that list words expand"
        );
        assert_eq!(shell_words("add f{1..3}"), None);
    }

    #[test]
    fn foreach_keeps_the_shell_command_in_one_argument() {
        assert_eq!(
            foreach_args(true, &["git log | head"]),
            ["submodule", "foreach", "--recursive", "git log | head"]
        );
        assert_eq!(
            foreach_args(false, &["cd src"]),
            ["submodule", "foreach", "cd src"]
        );
    }
}
