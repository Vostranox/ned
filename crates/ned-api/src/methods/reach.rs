// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Which files an agent may access without asking. Check real paths and pin the
//! approved target so a symlink cannot redirect a pending call. Ask before resolving
//! a different host because even a lookup would connect.

use std::path::{Component, Path, PathBuf, Prefix};
use std::rc::Rc;

use ned_base::SessionId;
use ned_core::edit::open_tx::Origin;
use ned_core::files::location::interpretations;
use ned_core::files::sync::dangling_referent;
use ned_core::project::root::find_root;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, Editor};
use ned_platform::fs::ssh::{self, RemoteName};
use ned_platform::fs::{FileKind, Vfs};
use ned_platform::path::{below, shown};
use ned_proc::ChildContext;
use ned_rpc::RpcError;

use super::buffer::{excluded, not_for_agents};
use super::{MethodCx, failure, gone};
use crate::server::question::Subject;

type FindProject = dyn Fn(&Editor, Option<SessionId>) -> Option<PathBuf>;

#[derive(Clone)]
pub struct AgentProject(pub Rc<FindProject>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Named {
    File {
        /// `path_location` of the call.
        located: bool,
    },
    /// Git message files are in reach even in a linked worktree's main `.git` directory.
    Edited {
        /// `path_location` of the call.
        located: bool,
    },
    Worktree,
    /// Only a different host needs approval before review. Use [`withheld`] to keep
    /// out-of-reach review text from agents.
    Reviewed,
}

/// Takes an absolute path. If confirmation is needed, use the updated `path` for the call.
pub async fn vet(
    cx: &MethodCx,
    method: &str,
    path: &mut String,
    named: Named,
) -> Result<Option<Subject>, RpcError> {
    let (session, given) = (cx.caller.session, PathBuf::from(&*path));
    let beyond = cx
        .core
        .spawn_call(Origin::Api(cx.caller.id), move |core| {
            Box::pin(async move {
                let dir = work_dir(&core, session)?;
                beyond(&core, dir, &given, named).await
            })
        })
        .await
        .map_err(gone)??;
    Ok(beyond.map(|beyond| {
        if let Some(real) = beyond.path {
            *path = real;
        }
        Subject::new(&format!("{method} {}", beyond.place))
    }))
}

/// Withhold the text when the editor cannot determine access.
pub async fn withheld(core: &AsyncCx, dir: Option<PathBuf>, path: &Path) -> bool {
    let named = Named::File { located: false };
    !matches!(beyond(core, dir, path, named).await, Ok(None))
}

pub fn work_dir(core: &AsyncCx, session: Option<SessionId>) -> Result<Option<PathBuf>, RpcError> {
    core.read(|r| {
        let ed = r.editor();
        let find = ed.ext.get::<AgentProject>()?;
        (find.0)(ed, session)
    })
    .map_err(|err| failure(&err))
}

struct Beyond {
    place: String,
    path: Option<String>,
}

async fn beyond(
    core: &AsyncCx,
    dir: Option<PathBuf>,
    path: &Path,
    named: Named,
) -> Result<Option<Beyond>, RpcError> {
    let vfs = &*core.services().vfs;
    // A name with a line may stand for the file of that very name or for the one before the line.
    let names: Vec<&Path> = match named {
        Named::File { located: true } | Named::Edited { located: true } => {
            interpretations(path).map(|(file, _)| file).collect()
        }
        _ => vec![path],
    };
    let opens = matches!(named, Named::File { .. } | Named::Edited { .. });
    if opens && let Some(name) = names.iter().find(|name| excluded(name)) {
        return Err(not_for_agents(name));
    }
    let project = project(core, dir).await;
    let own_host = project.as_deref().and_then(machine);
    let mut places = Vec::new();
    for name in names {
        // Agents can already read open files outside the project unless a name is excluded.
        if opens && visited(core, name)? {
            continue;
        }
        if let Some(host) = machine(name)
            && Some(&host) != own_host.as_ref()
        {
            return Ok(Some(Beyond {
                place: host,
                path: None,
            }));
        }
        if named == Named::Reviewed {
            continue;
        }
        let place = resolved(vfs, name).await;
        if opens && excluded(&place) {
            return Err(not_for_agents(name));
        }
        if matches!(named, Named::Edited { .. }) && edited_by_git(&place) {
            continue;
        }
        places.push((name, place));
    }
    if places.is_empty() {
        return Ok(None);
    }
    let reach = within_reach(core, project.as_deref()).await;
    let outside = |(_, place): &(&Path, PathBuf)| reach.iter().all(|dir| below(place, dir).is_none());
    let Some((name, place)) = places.into_iter().find(outside) else {
        return Ok(None);
    };
    // Keep the line and column suffix when replacing the link with its target.
    let line = path
        .to_str()
        .zip(name.to_str())
        .and_then(|(path, name)| path.strip_prefix(name))
        .unwrap_or_default();
    let real = place.to_str().map(|_| format!("{}{line}", shown(&place)));
    let is_dir = vfs
        .stat(&place)
        .await
        .is_ok_and(|stat| stat.kind == FileKind::Dir);
    let dir = match ssh::parent(&place) {
        Some(parent) if !is_dir => parent,
        _ => place,
    };
    Ok(Some(Beyond {
        place: shown(&dir).into_owned(),
        path: real,
    }))
}

/// Never grant access to the whole home directory through a project root.
async fn project(core: &AsyncCx, dir: Option<PathBuf>) -> Option<PathBuf> {
    let dir = dir?;
    let root = find_root(core, &dir).await.ok().flatten().map(|root| root.dir);
    root.into_iter().chain([dir]).find(|dir| !holds_home(dir))
}

fn holds_home(dir: &Path) -> bool {
    ned_platform::dirs::home().is_some_and(|home| below(&home, dir).is_some())
}

/// Child processes may use a different temporary directory from ned.
async fn within_reach(core: &AsyncCx, project: Option<&Path>) -> Vec<PathBuf> {
    let services = core.services();
    let env = services.env.build(ChildContext::Agent, &[]);
    let given = ["TMPDIR", "TMP", "TEMP"]
        .into_iter()
        .filter_map(|name| ned_proc::env::var(&env, name).map(PathBuf::from));
    let mut dirs = Vec::new();
    for dir in given.chain([std::env::temp_dir()]) {
        if dir.is_absolute() && !holds_home(&dir) {
            dirs.push(resolved(&*services.vfs, &dir).await);
        }
    }
    if let Some(project) = project {
        dirs.push(resolved(&*services.vfs, project).await);
    }
    dirs
}

fn visited(core: &AsyncCx, path: &Path) -> Result<bool, RpcError> {
    let found = core
        .update(|cx| {
            let ed = cx.editor();
            let file = ed.buffers.get(ed.buffers.visiting(path)?)?.file.as_ref()?;
            let mut paths = [&file.path]
                .into_iter()
                .chain(&file.canonical)
                .chain(&file.former);
            Some(paths.any(|path| excluded(path)))
        })
        .map_err(|err| failure(&err))?;
    match found {
        Some(true) => Err(not_for_agents(path)),
        found => Ok(found.is_some()),
    }
}

pub fn machine(path: &Path) -> Option<String> {
    let path = ssh::as_remote(path);
    if let Some(name) = RemoteName::parse(&path) {
        return Some(name.prefix());
    }
    match path.components().next() {
        Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..)) =>
        {
            Some(shown(Path::new(prefix.as_os_str())).into_owned())
        }
        _ => None,
    }
}

/// Match the usual system limit for symlink traversal.
const MAX_LINKS: usize = 40;

/// Resolve dangling links too. Append missing components to the nearest existing ancestor.
async fn resolved(vfs: &dyn Vfs, path: &Path) -> PathBuf {
    let mut at = path.to_path_buf();
    let mut missing = Vec::new();
    let mut links = 0;
    loop {
        if let Ok(real) = vfs.canonicalize(&at).await {
            return missing.iter().rev().fold(real, |dir, name| dir.join(name));
        }
        if let Some(target) = dangling_referent(vfs, &at).await {
            links += 1;
            if links > MAX_LINKS {
                return path.to_path_buf();
            }
            at = target;
            continue;
        }
        let (Some(up), Some(name)) = (ssh::parent(&at), at.file_name()) else {
            return path.to_path_buf();
        };
        missing.push(name.to_os_string());
        at = up;
    }
}

fn edited_by_git(path: &Path) -> bool {
    path.iter().any(|part| part == ".git")
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(ned_core::edit_session::written_for_git)
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_says_which_machine_it_is_on() {
        assert_eq!(machine(Path::new("/etc/hosts")), None);
        assert_eq!(
            machine(Path::new("/ssh:u@h#22:/etc/hosts")).as_deref(),
            Some("/ssh:u@h#22:")
        );
        let share = machine(Path::new(r"\\server\share\dir\a.txt"));
        if ned_platform::RUNNING_ON_WINDOWS {
            assert_eq!(share.as_deref(), Some("//server/share"));
        } else {
            assert_eq!(share, None);
        }
    }

    #[test]
    fn only_gits_own_files_are_edited_for_git() {
        for name in ["COMMIT_EDITMSG", "git-rebase-todo", "worktrees/x/MERGE_MSG"] {
            assert!(edited_by_git(&Path::new("/p/.git").join(name)), "{name}");
        }
        assert!(!edited_by_git(Path::new("/p/.git/config")));
        assert!(!edited_by_git(Path::new("/p/COMMIT_EDITMSG")));
    }
}
