// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Directory status events share names and arguments with `ned_dir::git`.
//! Git uses canonical paths, but a listing opened through a symlink needs answers
//! under the names it displays.

use std::collections::hash_map::Entry;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::{Either, select};
use ned_base::{BufferId, CancelToken, Generation, Prio};
use ned_core::command::{Args, StaticPlace, cancellable};
use ned_core::event::bus::{Scope, Subscription};
use ned_core::event::kinds::EventKind;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::value::{Callback, Handle, Value};
use ned_core::{AsyncCx, CmdError, CmdResult, Cx, Invocation};
use ned_git::cli::Invocation as GitInvocation;
use ned_git::parse::quoted_path::RepoPath;
use ned_git::parse::status_v2::{Change, Code, Status};
use ned_git::repo::class::Classes;
use ned_git::{RepoEvent, RepoHandle, RepoSnapshot, Scopes};
use ned_platform::fs::Vfs;
use rustc_hash::{FxHashMap, FxHashSet};
use tokio::sync::broadcast::error::RecvError;

use crate::menus;
use crate::process_buffer::{self, GitRun};
use crate::sections;

const WANTED: &str = "dir.git_wanted";

const STATES: &str = "dir.git_states";

const ACTION: &str = "dir.git_action";

fn state_of(change: &Change) -> Option<&'static str> {
    Some(match change {
        Change::Unmerged { .. } => "conflict",
        Change::Untracked => "unregistered",
        Change::Ignored => return None,
        Change::Tracked { index, worktree, .. } => match (index, worktree) {
            (_, Code::Deleted) | (Code::Deleted, _) => "removed",
            (Code::Added, Code::Unmodified) => "added",
            _ => "edited",
        },
    })
}

struct Shown {
    canonical: PathBuf,
    root: PathBuf,
    /// `None` for search results, which can show any path below the root.
    dirs: Option<FxHashMap<PathBuf, PathBuf>>,
}

impl Shown {
    fn listed(&self, parent: &Path, child: &Path) -> Option<PathBuf> {
        let listed = match &self.dirs {
            Some(dirs) => dirs.get(parent)?.join(child.file_name()?),
            None => self.root.join(child.strip_prefix(&self.canonical).ok()?),
        };
        // The listing uses `/` on Windows too.
        Some(ned_platform::path::into_shown(listed))
    }
}

/// A directory is unregistered only when all its changes are untracked files.
/// Keep the reply proportional to the listing by including only visible entries.
fn states_under(status: &Status, worktree: &Path, shown: &Shown) -> Vec<(PathBuf, &'static str)> {
    let mut states: FxHashMap<PathBuf, &'static str> = FxHashMap::default();
    for entry in &status.entries {
        let Some(state) = state_of(&entry.change) else {
            continue;
        };
        let name = entry.path.as_bytes();
        let path = RepoPath::from_bytes(name.strip_suffix(b"/").unwrap_or(name)).under(worktree);
        let summary = if state == "unregistered" {
            "unregistered"
        } else {
            "edited"
        };
        let mut child: &Path = &path;
        let mut own = true;
        while let Some(parent) = child.parent().filter(|p| p.starts_with(&shown.canonical)) {
            if let Some(listed) = shown.listed(parent, child) {
                if own {
                    states.insert(listed, state);
                } else {
                    let slot = states.entry(listed).or_insert(summary);
                    if *slot == "unregistered" && summary == "edited" {
                        *slot = "edited";
                    }
                }
            }
            own = false;
            child = parent;
        }
    }
    states.into_iter().collect()
}

fn states_value(states: Vec<(PathBuf, &'static str)>) -> Value {
    let map = states
        .into_iter()
        .map(|(path, state)| {
            (
                Arc::from(ned_platform::path::shown(&path).as_ref()),
                Value::Str(Arc::from(state)),
            )
        })
        .collect();
    Value::Map(Rc::new(map))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Wanted {
    root: Arc<str>,
    dirs: Option<Vec<Arc<str>>>,
}

impl Wanted {
    fn of(args: &[Value]) -> Option<Wanted> {
        let text = |v: &Value| match v {
            Value::Str(s) => Some(Arc::clone(s)),
            _ => None,
        };
        let root = text(args.first()?)?;
        let dirs = match args.get(1) {
            Some(Value::List(dirs)) => Some(dirs.iter().filter_map(text).collect()),
            _ => None,
        };
        Some(Wanted { root, dirs })
    }

    async fn shown(&self, core: &AsyncCx) -> Option<Shown> {
        let vfs = Arc::clone(&core.services().vfs);
        let root = PathBuf::from(&*self.root);
        let canonical = vfs.canonicalize(&root).await.ok()?;
        let dirs = match &self.dirs {
            None => None,
            Some(dirs) => {
                let mut map = FxHashMap::default();
                map.insert(canonical.clone(), root.clone());
                for dir in dirs.iter().map(|d| PathBuf::from(&**d)) {
                    if let Ok(real) = vfs.canonicalize(&dir).await {
                        map.insert(real, dir);
                    }
                }
                Some(map)
            }
        };
        Some(Shown {
            canonical,
            root,
            dirs,
        })
    }
}

struct Follower {
    wanted: Wanted,
    serial: u64,
    stop: CancelToken,
}

#[derive(Default)]
struct Following {
    by_buffer: FxHashMap<BufferId, Follower>,
    serial: u64,
}

/// A newer request may already have replaced this follower when it exits.
struct Leave {
    core: AsyncCx,
    b: BufferId,
    serial: u64,
}

impl Drop for Leave {
    fn drop(&mut self) {
        let (b, serial) = (self.b, self.serial);
        let _ = self.core.update(|cx| {
            let following = &mut cx.editor().ext.get_or_default::<Following>().by_buffer;
            if following.get(&b).is_some_and(|f| f.serial == serial) {
                following.remove(&b);
            }
        });
    }
}

fn answer(core: &AsyncCx, b: BufferId, wanted: &Wanted, states: Value) -> bool {
    let args = vec![Value::Str(Arc::clone(&wanted.root)), states];
    core.update(|cx| cx.emit(EventKind::Feature(Arc::from(STATES)), Some(b), args))
        .is_ok()
}

async fn computed(
    core: &AsyncCx,
    repo: &RepoHandle,
    snapshot: Arc<RepoSnapshot>,
    shown: &Arc<Shown>,
    stop: &CancelToken,
) -> Option<Value> {
    let (worktree, shown) = (repo.paths().worktree.clone(), Arc::clone(shown));
    let states = core
        .services()
        .cpu
        .run(Prio::Background, stop.clone(), move |_| {
            states_under(&snapshot.status, &worktree, &shown)
        })
        .await
        .ok()?;
    Some(states_value(states))
}

/// One snapshot can cover several queued events. Skip generations already sent.
async fn next_snapshot(
    repo: &RepoHandle,
    events: &mut tokio::sync::broadcast::Receiver<RepoEvent>,
    answered: Generation,
) -> Option<Arc<RepoSnapshot>> {
    loop {
        match events.recv().await {
            Ok(RepoEvent::Snapshot {
                generation, scopes, ..
            }) if scopes.contains(Scopes::STATUS) && generation > answered => {
                return Some(repo.snapshot());
            }
            Err(RecvError::Lagged(_)) => {
                let current = repo.snapshot();
                if current.generation > answered {
                    return Some(current);
                }
            }
            Ok(_) => {}
            Err(RecvError::Closed) => return None,
        }
    }
}

async fn follow(core: AsyncCx, b: BufferId, wanted: Wanted, stop: CancelToken) {
    let empty = || Value::Map(Rc::new(Default::default()));
    let Some(shown) = wanted.shown(&core).await.map(Arc::new) else {
        answer(&core, b, &wanted, empty());
        return;
    };
    let Ok(repo) = sections::repo(&core, &shown.root).await else {
        answer(&core, b, &wanted, empty());
        return;
    };
    let mut events = repo.subscribe();
    // Share scheduled scans with status views, including the pause after a slow one.
    let _interest = repo.interest(Scopes::STATUS);
    // Keep following after a failed read so the next change can restore the markers.
    let mut snapshot = repo
        .live_rows(Scopes::STATUS, &stop)
        .await
        .unwrap_or_else(|_| repo.snapshot());
    loop {
        let answered = snapshot.generation;
        let Some(states) = computed(&core, &repo, snapshot, &shown, &stop).await else {
            return;
        };
        if stop.is_cancelled() || !answer(&core, b, &wanted, states) {
            return;
        }
        let next = std::pin::pin!(next_snapshot(&repo, &mut events, answered));
        let stopped = std::pin::pin!(stop.cancelled());
        snapshot = match select(next, stopped).await {
            Either::Left((Some(next), _)) => next,
            Either::Left((None, _)) | Either::Right(_) => return,
        };
    }
}

fn start(cx: &mut Cx<'_>, b: BufferId, wanted: Wanted) {
    let following = cx.editor().ext.get_or_default::<Following>();
    following.serial += 1;
    let (serial, stop) = (following.serial, CancelToken::detached());
    let old = following.by_buffer.insert(
        b,
        Follower {
            wanted: wanted.clone(),
            serial,
            stop: stop.clone(),
        },
    );
    if let Some(old) = old {
        old.stop.cancel();
    }
    cx.spawn(TaskScope::Detached, "dired-vc", move |core| {
        Box::pin(async move {
            let _leave = Leave {
                core: core.clone(),
                b,
                serial,
            };
            follow(core, b, wanted, stop).await;
        })
    });
}

fn stop(cx: &mut Cx<'_>, b: BufferId) {
    if let Some(old) = cx.editor().ext.get_or_default::<Following>().by_buffer.remove(&b) {
        old.stop.cancel();
    }
}

/// A request without a root turns off the markers.
fn wanted(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(Value::Handle(Handle::Buffer(b))) = args.first() else {
        return Ok(Value::Nil);
    };
    let b = *b;
    let Some(wanted) = Wanted::of(&args[1..]) else {
        stop(cx, b);
        return Ok(Value::Nil);
    };
    let same = cx
        .editor()
        .ext
        .get::<Following>()
        .and_then(|f| f.by_buffer.get(&b))
        .is_some_and(|f| f.wanted == wanted);
    if !same {
        start(cx, b, wanted);
    }
    Ok(Value::Nil)
}

fn killed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(Value::Handle(Handle::Buffer(b))) = args.first()
        && cx
            .editor()
            .ext
            .get::<Following>()
            .is_some_and(|f| f.by_buffer.contains_key(b))
    {
        stop(cx, *b);
    }
    Ok(Value::Nil)
}

fn native(arg: &Value) -> Option<&Path> {
    match arg {
        Value::Handle(Handle::Payload(path)) => path.downcast_ref::<PathBuf>().map(PathBuf::as_path),
        _ => None,
    }
}

/// Exports can list files outside the root. Never follow the selected symlink itself.
async fn relative(
    vfs: &dyn Vfs,
    worktree: &Path,
    root: &Path,
    files: &[Value],
) -> Result<Vec<RepoPath>, CmdError> {
    let real = vfs
        .canonicalize(root)
        .await
        .unwrap_or_else(|_| root.to_path_buf());
    let mut paths = Vec::with_capacity(files.len());
    let mut parents = FxHashMap::default();
    let mut verified = FxHashSet::default();
    for value in files {
        let path = native(value).ok_or_else(|| CmdError::user("No file to act on"))?;
        let invalid = || {
            let name = ned_platform::path::shown(path);
            CmdError::UserLiteral(format!("Cannot stage {name} in this repository").into())
        };
        let file = if let Ok(rest) = path.strip_prefix(root) {
            real.join(rest)
        } else {
            let (parent, name) = path.parent().zip(path.file_name()).ok_or_else(invalid)?;
            let dir = match parents.entry(parent) {
                Entry::Occupied(e) => e.into_mut(),
                Entry::Vacant(e) => e.insert(vfs.canonicalize(parent).await.map_err(|_| invalid())?),
            };
            dir.join(name)
        };
        let relative = crate::point::relative_path(&file, worktree).ok_or_else(invalid)?;
        let mut parts = relative.as_bytes().split(|&b| b == b'/');
        if parts.any(|part| part.eq_ignore_ascii_case(b".git")) {
            continue;
        }
        // Windows can have distinct directories whose names differ only in case.
        // Check the worktree ancestor, leaving the selected file or link untouched.
        if !file.starts_with(worktree) {
            let job = ned_platform::remote::wsl::job_dir(ned_platform::remote::wsl::Feature::Git, &file);
            let depth = relative.relative_in(worktree).components().count();
            let ancestor = job.ancestors().nth(depth).ok_or_else(invalid)?;
            if ancestor != worktree && verified.insert(ancestor.to_owned()) {
                let ids = vfs
                    .entry_ids(vec![worktree.to_owned(), ancestor.to_owned()])
                    .await
                    .map_err(|_| invalid())?;
                if !matches!(ids.as_slice(), [Ok(a), Ok(b)] if a == b) {
                    return Err(invalid());
                }
            }
        }
        paths.push(relative);
    }
    Ok(paths)
}

async fn act(
    core: &AsyncCx,
    b: BufferId,
    root: &Path,
    action: &str,
    files: &[Value],
    quit: &CancelToken,
) -> Result<(), CmdError> {
    if action == "create" {
        let shown: Arc<str> = Arc::from(ned_platform::path::shown(root).as_ref());
        let vfs = Arc::clone(&core.services().vfs);
        let real = vfs
            .canonicalize(root)
            .await
            .unwrap_or_else(|_| root.to_path_buf());
        if sections::repo(core, root)
            .await
            .is_ok_and(|repo| repo.paths().worktree == real)
        {
            return Err(CmdError::user(format!("{shown} is a git repository already")));
        }
        let runner = core.update(sections::service)?.runner(root);
        let init = GitInvocation::new(Classes::REFS | Classes::CONFIG, ["init"]);
        runner
            .run(&init, CancelToken::detached())
            .await
            .and_then(|out| out.checked("init"))
            .map_err(sections::git_error)?;
        // No states: the listing asks for them again, now that it is in a work tree.
        let again = vec![Value::Str(Arc::clone(&shown)), Value::Nil];
        core.update(|cx| {
            cx.emit(EventKind::Feature(Arc::from(STATES)), Some(b), again);
            cx.editor()
                .message(format!("Initialized a git repository in {shown}"))
        })?;
        return Ok(());
    }
    let preparing = ned_git::remote::is_remote(root)
        .then(|| ned_core::redisplay::modeline::running(core, ACTION, "Preparing git add"))
        .transpose()?;
    let repo = cancellable(quit, sections::repo(core, root)).await??;
    let paths = relative(&*core.services().vfs, &repo.paths().worktree, root, files);
    let files = cancellable(quit, paths).await??;
    drop(preparing);
    if files.is_empty() {
        return Err(CmdError::user("No file to act on"));
    }
    let op = ned_git::WriteOp::stage_untracked(&files, false);
    // Quit stops preparation only. Once submitted, the write has its own lifetime.
    quit.check()?;
    process_buffer::run(core, &repo, GitRun::Write(op)).await?;
    let names: Vec<String> = files.iter().map(|p| p.heading().into_owned()).collect();
    let text = format!("Staged {}: c c in git's status commits", names.join(", "));
    core.update(|cx| {
        sections::rescan(&repo, Scopes::STATUS_BUFFER);
        cx.editor().message(text);
    })?;
    Ok(())
}

fn action(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let (
        Some(Value::Handle(Handle::Buffer(b))),
        Some(root),
        Some(Value::Str(what)),
        Some(Value::List(files)),
    ) = (
        args.first(),
        args.get(1).and_then(native),
        args.get(2),
        args.get(3),
    )
    else {
        return Ok(Value::Nil);
    };
    let quit = if ned_git::remote::is_remote(root) {
        CancelToken::quit_scoped(&cx.services().interrupt.quit)
    } else {
        CancelToken::detached()
    };
    let (b, root, what, files) = (*b, root.to_path_buf(), Arc::clone(what), Rc::clone(files));
    cx.spawn(TaskScope::Detached, "dired-vc-action", move |core| {
        Box::pin(async move {
            if let Err(err) = act(&core, b, &root, &what, &files, &quit).await {
                let _ = core.update(|cx| cx.editor().report_error("dir git", &err));
            }
        })
    });
    Ok(Value::Nil)
}

const MENU: &str = "dir.git";

const DIR_MODE: &str = "dir";

async fn vc_menu(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let in_listing = core.read(|r| {
        let ed = r.editor();
        let dir_mode = ned_core::mode::named(ed, DIR_MODE);
        ed.buffers
            .get(inv.buffer)
            .is_some_and(|b| Some(b.major) == dir_mode)
    })?;
    if !in_listing {
        return Err(CmdError::user("Not in a directory listing"));
    }
    menus::open(&core, &inv, MENU).await
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    crate::suffixes::register_in(
        reg,
        StaticPlace::Modes(&["dir"]),
        &[(
            "dir.git_menu",
            "In a directory listing (`dir.open`): open its git menu: stage the marked files, or make the \
             directory a git repository.",
            |c, i, a| Box::pin(vc_menu(c, i, a)),
        )],
    )?;
    type Hook = fn(&mut Cx<'_>, &[Value]) -> Result<Value, CmdError>;
    let hooks: [(EventKind, Hook); 3] = [
        (EventKind::Feature(Arc::from(WANTED)), wanted),
        (EventKind::Feature(Arc::from(ACTION)), action),
        (EventKind::BufferKilled, killed),
    ];
    for (kind, run) in hooks {
        reg.on(Subscription {
            id: Default::default(),
            kind,
            priority: 0,
            scope: Scope::Global,
            once: false,
            is_async: false,
            callback: Callback::Rust(Rc::new(run)),
            owner: reg.unit(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[expect(
        clippy::disallowed_methods,
        reason = "the test owns its runtime and temporary directories"
    )]
    #[tokio::test]
    async fn exported_paths_must_belong_to_the_same_worktree() {
        let scratch = ned_platform::test_tools::Scratch::new("dir-git-paths").unwrap();
        let vfs = ned_platform::fs::LocalVfs::new(ned_base::CpuPool::new(ned_base::PoolConfig::small()));
        let dir = vfs.canonicalize(&scratch).await.unwrap();
        let top = dir.join("App");
        let root = top.join("src");
        std::fs::create_dir_all(&root).unwrap();
        let file = |path: PathBuf| Value::Handle(Handle::Payload(Arc::new(path)));
        let mut files = [file(root.join("a")), file(top.join("b"))];
        assert_eq!(
            relative(&vfs, &top, &root, &files).await.unwrap(),
            [RepoPath::from("src/a"), RepoPath::from("b")]
        );
        let other = dir.join("app");
        let distinct = !other.exists();
        std::fs::create_dir_all(&other).unwrap();
        files[1] = file(other.join("b"));
        let result = relative(&vfs, &top, &root, &files).await;
        if distinct {
            assert!(
                result.is_err(),
                "no subset and no file from App in place of app/b"
            );
        } else if ned_platform::RUNNING_ON_WINDOWS {
            assert_eq!(result.unwrap()[1], RepoPath::from("b"));
        }
    }
}
