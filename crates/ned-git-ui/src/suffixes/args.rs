// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::ffi::OsString;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ned_base::{BufferId, Pos};
use ned_core::command::{ArgSpec, ArgValue};
use ned_core::prompt::{Asker, ask};
use ned_core::{AsyncCx, CmdError, Cx, Editor, Invocation};
use ned_text::Text;

use crate::sections;

/// Include the trailing `=` in `flag`.
pub(crate) fn arg_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter().find_map(|a| a.strip_prefix(flag))
}

pub(crate) fn without(args: &[String], flags: &[&str]) -> Vec<String> {
    args.iter()
        .filter(|a| !flags.iter().any(|f| a.starts_with(f)))
        .cloned()
        .collect()
}

pub(crate) fn git_path(cwd: &Path, dir: &Path) -> Result<OsString, CmdError> {
    use ned_platform::{fs::ssh::RemoteName, remote::wsl};
    let cwd = wsl::job_dir(wsl::Feature::Git, cwd);
    let dir = wsl::job_dir(wsl::Feature::Git, dir);
    match (RemoteName::parse(&cwd), RemoteName::parse(&dir)) {
        (None, None) => Ok(dir.into_owned().into_os_string()),
        (Some(repo), Some(name)) if repo.hops() == name.hops() => {
            let dir = RemoteName::operand(&dir).map_err(|err| CmdError::user(err.to_string()))?;
            if ned_platform::path::is_posix_absolute(dir.path()) {
                return Ok(dir.path().as_os_str().to_owned());
            }
            let host = ned_platform::remote::hosts()
                .and_then(|hosts| hosts.connection(&dir).probe())
                .ok_or_else(|| CmdError::user("Cannot resolve the remote home directory"))?;
            Ok(dir.host_path(&host.home).into_os_string())
        }
        _ => Err(CmdError::user("Choose a directory on the repository's host")),
    }
}

/// Translate directory options only for the process. Menu history and visits keep editor paths.
pub(crate) fn directory_args(cwd: &Path, args: &mut [String], flags: &[&str]) -> Result<(), CmdError> {
    for arg in args {
        if let Some(flag) = flags.iter().find(|flag| arg.starts_with(**flag)) {
            let path = git_path(cwd, Path::new(&arg[flag.len()..]))?;
            *arg = format!("{flag}{}", path.to_string_lossy());
        }
    }
    Ok(())
}

pub(crate) fn active_region(ed: &Editor, inv: &Invocation) -> Option<(BufferId, Range<Pos>)> {
    let view = ed.views.get(inv.view)?;
    let region = view
        .sels
        .region
        .is_active()
        .then(|| view.sels.region(view.sels.primary_index()))
        .flatten()
        .filter(|r| !r.is_empty())?;
    Some((view.buffer, region))
}

/// A region ending at the start of a line excludes that line.
pub(crate) fn region_lines(text: &Text, region: &Range<Pos>) -> (u32, u32) {
    let first = text.line_of(region.start);
    let last = text.line_of(region.end.saturating_sub(1).max(region.start));
    (first, last)
}

pub(crate) fn region_commits(cx: &mut Cx<'_>, inv: &Invocation) -> Vec<Arc<str>> {
    region_revisions(cx, inv, crate::revision::is_commit)
}

/// Keep display order here so callers can choose whether to reverse an oldest-first log.
pub(crate) fn region_revisions(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    accepts: fn(&sections::SectionValue) -> bool,
) -> Vec<Arc<str>> {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let Some((b, region)) = active_region(ed, inv) else {
        return Vec::new();
    };
    let Some(text) = ed.buffers.get(b).map(|buffer| buffer.text().clone()) else {
        return Vec::new();
    };
    let (first, last) = region_lines(&text, &region);
    let mut revs: Vec<Arc<str>> = Vec::new();
    for line in first..=last {
        let value = sections::value_at(ed, b, text.line_range(line).start);
        let rev = value.filter(accepts).and_then(|v| v.rev);
        if let Some(rev) = rev
            && revs.last() != Some(&rev)
        {
            revs.push(rev);
        }
    }
    revs
}

/// Cherry buffers and reversed logs list commits oldest first.
pub(crate) fn region_newest_first(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    accepts: fn(&sections::SectionValue) -> bool,
) -> Vec<Arc<str>> {
    let mut revs = region_revisions(cx, inv, accepts);
    let ed = cx.editor();
    let oldest_first = ed.views.get(inv.view).is_some_and(|view| {
        crate::log::oldest_first(ed, view.buffer) || crate::cherry::is_cherry_buffer(ed, view.buffer)
    });
    if oldest_first {
        revs.reverse();
    }
    revs
}

pub(crate) async fn read_path(
    core: &AsyncCx,
    inv: &Invocation,
    prompt: &str,
    must_exist: bool,
    dir_only: bool,
) -> Result<PathBuf, CmdError> {
    let spec = ArgSpec::File {
        prompt: Arc::from(prompt),
        must_exist,
        dir_only,
    };
    let file = if must_exist && !dir_only {
        crate::point::AtPoint::read(core, inv)?.file
    } else {
        None
    };
    let answer = match file.as_deref() {
        Some(path) => ned_core::prompt::ask_file_with_default(core, Asker::of(inv), &spec, path).await?,
        None => ask(core, Asker::of(inv), &spec, None).await?,
    };
    match answer {
        ArgValue::Path(path) => Ok(path),
        _ => Err(CmdError::user("No file given")),
    }
}

pub(crate) async fn read_directory_in(
    core: &AsyncCx,
    inv: &Invocation,
    prompt: &str,
    offered: &Path,
    history: &str,
) -> Result<PathBuf, CmdError> {
    let spec = ArgSpec::File {
        prompt: Arc::from(prompt),
        must_exist: false,
        dir_only: true,
    };
    match ned_core::prompt::ask_file_in(core, Asker::of(inv), &spec, offered, history).await? {
        ArgValue::Path(path) => Ok(path),
        _ => Err(CmdError::user("No directory given")),
    }
}
