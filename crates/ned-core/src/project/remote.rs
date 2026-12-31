// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Probe all ancestor markers in one host request. A failed probe leaves the last answer intact.
//! Keep the host in the root name so identical paths on different hosts have separate trust pins.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::ErrorKind;
use ned_platform::fs::ssh::{Connection, RemoteName};
use ned_platform::remote::{container, host, sudo};

use crate::command::args::Args;
use crate::command::invocation::Invocation;
use crate::files::remote::hosts;
use crate::project::root::{absolute, normalize};
use crate::registry::{RegisterError, Registrar};
use crate::{AsyncCx, CmdError, CmdResult, CommandDef, Handler};

/// With no markers, use the cached home if available and skip the host request.
pub(super) async fn probe(
    core: &AsyncCx,
    dir: &Path,
    markers: &[Arc<str>],
) -> Result<(PathBuf, Option<PathBuf>), CmdError> {
    if markers.is_empty() {
        return Ok((core.read(|r| absolute(r.editor(), dir))?, None));
    }
    let name = RemoteName::parse(dir).ok_or_else(|| CmdError::user("Invalid remote directory"))?;
    let conn = core
        .read(|r| hosts(r.editor()).map(|hosts| hosts.connection(&name)))?
        .ok_or_else(|| CmdError::user("No remote hosts in this editor"))?;
    walk(&conn, &name, markers)
        .await
        .map_err(|err| CmdError::failed(ErrorKind::of_io(&err), &format!("{}: {err}", dir.display())))
}

/// Expands both remote names with the home used for the successful batch.
async fn walk(
    conn: &Connection,
    name: &RemoteName,
    markers: &[Arc<str>],
) -> io::Result<(PathBuf, Option<PathBuf>)> {
    let start = |home: &Path| normalize(&name.host_path(home));
    let (probe, answers) = conn
        .stat_paths(|home| marker_paths(&start(home), markers))
        .await?;
    let start = start(&probe.home);
    let root = marked_ancestor(&start, markers.len(), &answers)?.map(|dir| name.with_path(dir).to_path());
    Ok((name.with_path(&start).to_path(), root))
}

fn marker_paths(start: &Path, markers: &[Arc<str>]) -> Vec<PathBuf> {
    start
        .ancestors()
        .flat_map(|ancestor| {
            markers
                .iter()
                .map(move |marker| ned_platform::path::into_shown(ancestor.join(&**marker)))
        })
        .collect()
}

fn marked_ancestor<'a>(
    start: &'a Path,
    count: usize,
    answers: &[io::Result<ned_platform::fs::Stat>],
) -> io::Result<Option<&'a Path>> {
    for (dir, stats) in start.ancestors().zip(answers.chunks(count)) {
        // A sibling marker can confirm this directory, but a parent cannot rule it out.
        if stats.iter().any(Result::is_ok) {
            return Ok(Some(dir));
        }
        for err in stats.iter().filter_map(|s| s.as_ref().err()) {
            if !matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) {
                return Err(io::Error::new(err.kind(), err.to_string()));
            }
        }
    }
    Ok(None)
}

fn cleanup(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (all, buffer_key) = core.read(|r| {
            let ed = r.editor();
            let all = hosts(ed).map(|hosts| (Arc::clone(hosts), hosts.connections()));
            let key = inv
                .directory(ed)
                .as_deref()
                .and_then(RemoteName::parse)
                .map(|name| name.key());
            (all, key)
        })?;
        let Some((hosts, connections)) = all else {
            return Err(CmdError::user("No remote hosts in this editor"));
        };
        let chosen: Vec<Arc<Connection>> = connections
            .into_iter()
            .filter(|conn| buffer_key.as_ref().is_none_or(|key| conn.key() == key))
            .collect();
        if chosen.is_empty() {
            return Err(CmdError::user("No connection to close"));
        }
        for conn in &chosen {
            host::forget(conn);
            let result = hosts.forget(conn.key()).await;
            core.update(|cx| {
                disconnected(
                    &mut cx.editor().projects,
                    &conn.key().prefix(),
                    &conn.label(),
                    result,
                )
            })??;
        }
        Ok(())
    })
}

fn disconnected(
    projects: &mut super::ProjectCache,
    prefix: &str,
    label: &str,
    result: io::Result<bool>,
) -> CmdResult {
    // The connection leaves the cache before its close can fail.
    projects.forget_under(prefix);
    result
        .map(|_| ())
        .map_err(|err| CmdError::user(format!("{label}: {err}")))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    sudo::register();
    container::register();
    crate::help::define_buffer_note(reg, |ed, buffer| {
        let dir = &ed.buffers.get(buffer)?.dir;
        let name = RemoteName::parse(dir)?;
        let probe = hosts(ed)?.probe(&name)?;
        Some(format!(
            "{} file attributes: {}",
            name.key().prefix(),
            probe.attributes.label()
        ))
    });
    reg.command(CommandDef::anywhere(
        "remote.cleanup",
        "Close the connection to the host of the current buffer's directory (to every host from a local \
         buffer) and forget what ned learned of it: the probe of its tools and PATH, and its projects' \
         roots (this machine's stay). The next access to the host connects again, asking for a password where it must; the \
         remote buffers keep their text.",
        Handler::Async(cleanup),
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::{ProjectRoot, root::dir_name};

    #[test]
    fn a_hosts_cleanup_forgets_its_roots_alone() {
        let root = |dir: &str| ProjectRoot {
            dir: PathBuf::from(dir),
            name: dir_name(Path::new(dir)),
        };
        let mut projects = crate::project::ProjectCache::default();
        projects.insert(PathBuf::from("/home/u/p"), Some(root("/home/u/p")));
        projects.insert(PathBuf::from("/ssh:h:/srv/p/src"), Some(root("/ssh:h:/srv/p")));
        projects.insert(PathBuf::from("/ssh:h2:/srv/p"), Some(root("/ssh:h2:/srv/p")));
        let before = projects.generation();
        assert!(
            disconnected(
                &mut projects,
                "/ssh:h:",
                "h",
                Err(io::ErrorKind::BrokenPipe.into())
            )
            .is_err()
        );
        assert!(projects.generation() != before);
        assert!(
            projects.lookup(Path::new("/ssh:h:/srv/p/src")).is_none(),
            "the host's root"
        );
        assert!(
            projects.lookup(Path::new("/home/u/p")).is_some(),
            "this machine's stays"
        );
        assert!(
            projects.lookup(Path::new("/ssh:h2:/srv/p")).is_some(),
            "another host's stays"
        );
    }
}
