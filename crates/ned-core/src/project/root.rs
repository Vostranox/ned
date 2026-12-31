// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Publish all levels of a walk together so the mode line and option store never see a partial path.

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use ned_base::ErrorKind;
use ned_platform::fs::ssh::{self, RemoteName};
use ned_platform::path::Style;

use super::{Entry, config, watch};
use crate::CmdError;
use crate::command::args::cancellable;
use crate::cx::{AsyncCx, Cx};
use crate::editor::Editor;
use crate::option::{OptValue, store};
use crate::project::ProjectRoot;
use crate::registry::{RegisterError, Registrar};

crate::declare_options! {
    /// The files and directories whose presence makes a directory a project root: the
    /// nearest directory holding any of them, the file's own first, is the root. `.ned` (the directory of
    /// `.ned/project.toml`) is one, so a subdirectory with its own `.ned/` is a project of its own inside a
    /// repository. Local changes to these markers take effect on open buffers.
    pub ROOT_MARKERS: Vec<Arc<str>> = "project.root_markers",
        default vec![Arc::from(".git"), Arc::from(".project"), Arc::from(".ned")], scopes GLOBAL,
        flags SAFE | PERSIST,
        example vec![Arc::from(".git"), Arc::from(".ned"), Arc::from("Cargo.toml")];
}

pub fn markers(ed: &Editor) -> Vec<Arc<str>> {
    let configured = ed
        .reg
        .options
        .id(ROOT_MARKERS.name)
        .and_then(|id| Vec::<Arc<str>>::from_value(&store::value(ed, id, None, None)));
    configured.unwrap_or_else(ROOT_MARKERS.default)
}

pub fn normalize(dir: &Path) -> PathBuf {
    match RemoteName::parse(dir) {
        Some(name) => name.with_path(&lexical(name.path(), true)).to_path(),
        None => lexical(dir, false),
    }
}

fn lexical(path: &Path, remote: bool) -> PathBuf {
    // A host's path is POSIX: `/srv` is absolute there whatever the system ned runs on.
    let absolute = if remote {
        ned_platform::path::is_posix_absolute(path)
    } else {
        path.is_absolute()
    };
    let mut normal = PathBuf::new();
    let mut kept_up = 0;
    let mut named = 0;
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir if named > 0 => {
                normal.pop();
                named -= 1;
            }
            Component::ParentDir if remote && !absolute => {
                normal.push("..");
                kept_up += 1;
            }
            Component::ParentDir => {
                normal.pop();
            }
            Component::Normal(part) if remote && part == "~" && named == 0 && kept_up == 0 => {
                // The home stands for a path only the host knows: what is above it is not lexical.
                normal.push(part);
                kept_up += 1;
            }
            Component::Normal(part) => {
                if remote {
                    ned_platform::remote::names::push_host_name(&mut normal, part);
                } else {
                    normal.push(part);
                }
                named += 1;
            }
            other => normal.push(other),
        }
    }
    ned_platform::path::into_shown(normal)
}

/// The cached root of `dir`: `None` when the cache does not know `dir`, `Some(None)` when `dir` belongs to
/// no project.
pub fn cached_root(ed: &Editor, dir: &Path) -> Option<Option<ProjectRoot>> {
    ed.projects.lookup(&absolute(ed, dir)).map(|root| root.cloned())
}

/// Only the path is known for unvisited directories such as session placeholders.
pub fn belongs_to(ed: &Editor, dir: &Path, root: &Path) -> bool {
    let dir = expanded(ed, dir);
    let root = expanded(ed, root);
    match ed.projects.lookup(&dir) {
        Some(Some(found)) => key(&found.dir) == key(&root),
        Some(None) => false,
        None => ned_platform::path::below(&dir, &root).is_some(),
    }
}

/// A declared project must keep its own root even inside another project.
pub async fn named_project(core: &AsyncCx, dir: &Path, declared: bool) -> Option<ProjectRoot> {
    let mut root = find_root(core, dir).await.ok()??;
    if declared && root.dir != normalize(dir) {
        return None;
    }
    let _ = config::load(core, &root).await;
    root.name = core.read(|r| display_name(r.editor(), &root.dir)).ok()?;
    Some(root)
}

pub fn display_name(ed: &Editor, dir: &Path) -> Arc<str> {
    cached_root(ed, dir)
        .flatten()
        .map_or_else(|| dir_name(dir), |root| root.name)
}

pub fn dir_name(dir: &Path) -> Arc<str> {
    Arc::from(
        dir.file_name()
            .map_or_else(|| dir.to_string_lossy(), |name| name.to_string_lossy())
            .as_ref(),
    )
}

/// Compare local Windows names as the file tree does. Keep the original spelling for display and I/O.
pub(super) fn key(dir: &Path) -> Cow<'_, Path> {
    key_in(dir, Style::HOST)
}

fn key_in(dir: &Path, style: Style) -> Cow<'_, Path> {
    if style == Style::Unix
        || ssh::is_remote(dir)
        || ned_platform::path::is_wsl_share_in(&dir.to_string_lossy())
    {
        return Cow::Borrowed(dir);
    }
    let mut key = ned_platform::path::into_shown(dir.to_path_buf());
    key.as_mut_os_str().make_ascii_lowercase();
    Cow::Owned(key)
}

/// File bindings keep their visited name. Project lookups and relative paths
/// resolve parent components and host homes without doing I/O during redisplay.
pub fn expanded<'a>(ed: &Editor, path: &'a Path) -> Cow<'a, Path> {
    if ssh::is_remote(path)
        && let Some(absolute) = crate::files::remote::hosts(ed).and_then(|hosts| hosts.absolute(path))
    {
        return Cow::Owned(normalize(&absolute));
    }
    if path.components().any(|part| part == Component::ParentDir) {
        return Cow::Owned(normalize(path));
    }
    Cow::Borrowed(path)
}

pub(super) fn absolute(ed: &Editor, dir: &Path) -> PathBuf {
    match expanded(ed, dir) {
        Cow::Borrowed(path) => normalize(path),
        Cow::Owned(path) => path,
    }
}

pub(crate) fn lookup<'a>(ed: &'a Editor, dir: &Path) -> Option<&'a ProjectRoot> {
    ed.projects.lookup(&expanded(ed, dir)).flatten()
}

/// The event passes the buffer followed by its previous root.
pub const CHANGED: &str = "project.root_changed";

pub use super::watch::{revisit, track};

/// Cached walks are absolute. Stop at the host's root before reaching the local filesystem.
pub(super) fn ancestors(dir: &Path) -> impl Iterator<Item = &Path> {
    let remote = ssh::is_remote(dir);
    dir.ancestors()
        .take_while(move |at| !remote || at.parent().is_some())
}

/// Recheck even a positive answer through the root itself. A watch may still be starting,
/// debouncing, or absent altogether.
/// A failed marker check leaves the cached answer intact.
pub async fn find_root(core: &AsyncCx, dir: &Path) -> Result<Option<ProjectRoot>, CmdError> {
    let dir = normalize(dir);
    let notice = format!("Finding project for {}", ned_platform::path::shown(&dir));
    let found = wait_for(
        core,
        Some(("project.root", notice)),
        discover(core, &dir, Search::Ancestors),
    )
    .await?;
    if let Some(inv) = core.invocation() {
        inv.cancel.check()?;
    }
    found
}

pub(super) async fn wait_for<T>(
    core: &AsyncCx,
    notice: Option<(&'static str, String)>,
    work: impl Future<Output = T>,
) -> Result<T, CmdError> {
    let Some(inv) = core.invocation() else {
        return Ok(work.await);
    };
    inv.cancel.check()?;
    // Quit must reach `inv.cancel` even after the input gate detaches a slow invocation.
    // The activity may offer quit on a different token in a task spawned by `command.pre`.
    let _quit = inv.cancel.offer_quit();
    let activity = match notice {
        Some((source, text)) => Some(crate::redisplay::modeline::RunningActivity::begin(
            core, source, text,
        )?),
        None => None,
    };
    let _offer = activity
        .is_none()
        .then(|| crate::runtime::gate::InterruptOffer::here(core.runtime()));
    cancellable(&inv.cancel, work).await
}

#[derive(Clone, Copy)]
pub(super) enum Search {
    Ancestors,
    /// A watch can stop at a directory that still inherits its parent's answer. If a root loses
    /// its last marker, the walk continues up the tree.
    Watched,
}

pub(super) async fn discover(
    core: &AsyncCx,
    dir: &Path,
    search: Search,
) -> Result<Option<ProjectRoot>, CmdError> {
    loop {
        let (names, order) = core.update(|cx| {
            let ed = cx.editor();
            (markers(ed), ed.projects.begin_walk())
        })?;
        let walk = if ssh::is_remote(dir) {
            let (start, found) = super::remote::probe(core, dir, &names).await?;
            let levels = ancestors(&start)
                .take_while(|at| found.as_ref().is_none_or(|root| at.starts_with(root)))
                .map(Path::to_path_buf)
                .collect();
            Walk { levels, found }
        } else {
            local(core, dir, &names, search).await?
        };
        let answer = core.update(|cx| {
            if markers(cx.editor()) != names {
                return None;
            }
            walk.publish(cx, order);
            Some(cached_root(cx.editor(), dir).flatten())
        })?;
        if let Some(root) = answer {
            return Ok(root);
        }
    }
}

struct Walk {
    levels: Vec<PathBuf>,
    found: Option<PathBuf>,
}

/// One confirmed marker suffices. Only confirmed misses let us move to the parent.
async fn marked(core: &AsyncCx, dir: &Path, markers: &[Arc<str>]) -> Result<bool, CmdError> {
    let paths = markers.iter().map(|m| dir.join(&**m)).collect();
    let stats = core
        .services()
        .vfs
        .stat_many_checked(paths)
        .await
        .map_err(|err| CmdError::failed(ErrorKind::of_io(&err), &err))?;
    if stats.iter().any(Result::is_ok) {
        return Ok(true);
    }
    for (marker, stat) in markers.iter().zip(stats) {
        ned_platform::fs::if_present(stat).map_err(|err| {
            let path = dir.join(&**marker);
            CmdError::failed(ErrorKind::of_io(&err), &format!("{}: {err}", path.display()))
        })?;
    }
    Ok(false)
}

/// A server's markers can differ from the project's, so bypass the project cache.
pub async fn marked_root(
    core: &AsyncCx,
    dir: &Path,
    markers: &[Arc<str>],
) -> Result<Option<PathBuf>, CmdError> {
    if markers.is_empty() {
        return Ok(None);
    }
    let dir = normalize(dir);
    if ssh::is_remote(&dir) {
        return Ok(super::remote::probe(core, &dir, markers).await?.1);
    }
    for at in dir.ancestors() {
        if marked(core, at, markers).await? {
            return Ok(Some(at.to_path_buf()));
        }
    }
    Ok(None)
}

async fn local(core: &AsyncCx, dir: &Path, markers: &[Arc<str>], search: Search) -> Result<Walk, CmdError> {
    let mut walk = Walk {
        levels: Vec::new(),
        found: None,
    };
    for at in dir.ancestors() {
        if core.read(|r| matches!(r.editor().projects.entry(key(at).as_ref()), Some(Entry::Ceiling)))? {
            break;
        }
        walk.levels.push(at.to_path_buf());
        if marked(core, at, markers).await? {
            walk.found = Some(at.to_path_buf());
            break;
        }
        // An unchanged unmarked level still inherits its parent's current answer.
        if matches!(search, Search::Watched)
            && at == dir
            && core.read(|r| matches!(r.editor().projects.entry(key(at).as_ref()), Some(Entry::Parent)))?
        {
            break;
        }
    }
    Ok(walk)
}

impl Walk {
    fn publish(self, cx: &mut Cx<'_>, order: u64) {
        let mut affected = HashSet::new();
        let ed = cx.editor();
        for dir in self.levels {
            let key = key(&dir).into_owned();
            let marked = self.found.as_ref() == Some(&dir);
            if !ed.projects.needs_update(&key, order, |old| {
                matches!((old, marked), (Entry::Root(_), true) | (Entry::Parent, false))
            }) {
                continue;
            }
            watch::affected(ed, &key, &mut affected);
            if marked {
                let name =
                    config::files(ed, &dir).map_or_else(|| dir_name(&dir), |files| config::name(ed, &files));
                ed.projects.record(
                    key,
                    Entry::Root(dir.clone()),
                    Some(ProjectRoot { dir, name }),
                    order,
                );
            } else {
                ed.projects.record(key, Entry::Parent, None, order);
            }
        }
        watch::refresh(cx, affected);
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    watch::install(reg);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_keys_fold_local_names_only() {
        let key = |s: &str| {
            let shown = ned_platform::path::shown_in(s, Style::Windows);
            key_in(Path::new(shown.as_ref()), Style::Windows).into_owned()
        };
        assert_eq!(key(r"\\?\C:\Repo\Sub"), key("c:/repo/sub"));
        assert_eq!(key(r"\\?\UNC\Server\Share\Repo"), key("//server/share/repo"));
        assert_ne!(key("/ssh:h:/Repo"), key("/ssh:h:/repo"));
        assert_ne!(key("//wsl$/Distro/Repo"), key("//wsl$/Distro/repo"));
    }

    #[test]
    fn a_hosts_path_normalizes_on_its_host() {
        let normal = |dir: &str| normalize(Path::new(dir));
        assert_eq!(
            normal("/ssh:h:/srv/app/../etc/."),
            PathBuf::from("/ssh:h:/srv/etc")
        );
        assert_eq!(
            normal("/ssh:h:/.."),
            PathBuf::from("/ssh:h:/"),
            "the host's root is its own parent"
        );
        assert_eq!(normal("/ssh:h:~/src/.."), PathBuf::from("/ssh:h:~"));
        assert_eq!(
            normal("/ssh:h:~/.."),
            PathBuf::from("/ssh:h:~/.."),
            "the home's parent is the host's to say"
        );
        assert_eq!(normal("/ssh:h:notes/../.."), PathBuf::from("/ssh:h:.."));
        assert_eq!(
            normal("/ssh:h:/src/x:notes"),
            PathBuf::from("/ssh:h:/src/x:notes")
        );
    }
}
