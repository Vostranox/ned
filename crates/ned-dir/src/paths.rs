// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::future::{LocalBoxFuture, join_all};
use ned_core::command::{Args, CmdError, CmdResult, Invocation, StaticPlace};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::kill::{KillEntry, kill_new};
use ned_core::registry::{RegisterError, Registrar};
use ned_platform::path::{Style, shown_trimmed_in};

use crate::buffer::{self, here, state};
use crate::marks::{MARKED, marked_in};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    Name,
    Dir,
    Full,
}

#[derive(Debug, PartialEq, Eq)]
struct Picked {
    paths: Vec<PathBuf>,
    marked: bool,
}

fn picked(cx: &mut Cx<'_>, inv: &Invocation, part: Part) -> Result<Picked, CmdError> {
    let (buf, at) = here(cx, inv)?;
    let ed = cx.editor();
    let marked = marked_in(ed, buf, MARKED);
    // `dir.copy_dir` always uses point, even when other files are marked.
    if part != Part::Dir && !marked.is_empty() {
        let paths = marked.iter().map(|e| e.path.clone()).collect();
        return Ok(Picked { paths, marked: true });
    }
    let file = buffer::entry_at(ed, buf, at)
        .filter(|(_, t)| !t.entry.is_dots())
        .map(|(_, t)| t.entry.path.clone());
    let path = match file {
        Some(file) if part == Part::Dir => file.parent().map_or(file.clone(), Path::to_path_buf),
        Some(file) => file,
        None => state(ed, buf)
            .map(|d| d.root.clone())
            .ok_or_else(buffer::not_listing)?,
    };
    Ok(Picked {
        paths: vec![path],
        marked: false,
    })
}

fn part_of(part: Part, path: &Path, style: Style) -> String {
    let name = path.file_name().filter(|_| part == Part::Name);
    if let Some(name) = name {
        return name.to_string_lossy().into_owned();
    }
    shown_trimmed_in(&path.to_string_lossy(), style)
}

fn copied(part: Part, picked: &Picked) -> (String, String) {
    let parts: Vec<String> = picked
        .paths
        .iter()
        .map(|p| part_of(part, p, Style::HOST))
        .collect();
    let text = parts.join(" ");
    let said = if picked.marked {
        let count = ned_core::list::header::Count::new(parts.len(), ned_core::list::header::Noun::FILE);
        format!("Copied {count}: {text}")
    } else {
        format!("Copied {text}")
    };
    (text, said)
}

/// Keep the original path when a link cannot be resolved.
async fn resolved(core: &AsyncCx, paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let vfs = Arc::clone(&core.services().vfs);
    let real = join_all(paths.iter().map(|path| vfs.canonicalize(path))).await;
    paths
        .into_iter()
        .zip(real)
        .map(|(path, real)| real.unwrap_or(path))
        .collect()
}

fn copy_part(core: AsyncCx, inv: Invocation, part: Part) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let mut picked = core.update(|cx| picked(cx, &inv, part))??;
        if inv.prefix.is_given() && part != Part::Name {
            picked.paths = resolved(&core, picked.paths).await;
        }
        let (text, said) = copied(part, &picked);
        if text.is_empty() {
            return Err(CmdError::user("Nothing to copy"));
        }
        core.update(|cx| {
            cx.editor().message_literal(said);
            kill_new(cx, KillEntry::text(text));
        })?;
        Ok(())
    })
}

fn copy_name(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    copy_part(core, inv, Part::Name)
}

fn copy_dir(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    copy_part(core, inv, Part::Dir)
}

fn copy_full(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    copy_part(core, inv, Part::Full)
}

/// Reserve the `path.copy_*` IDs for the remaps in `runtime/lua/ned/keys/dir.lua`.
pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    for remapped in ["path.copy_name", "path.copy_dir", "path.copy_full"] {
        reg.command_id(remapped)?;
    }
    buffer::define(
        reg,
        StaticPlace::Modes(&["dir"]),
        &[
            (
                "dir.copy_name",
                "Copy the names of the marked entries or the entry at point to the kill ring. With no \
                 marks or entry, copy the listed directory's name.",
                copy_name,
            ),
            (
                "dir.copy_dir",
                "Copy the directory of the entry at point or the listed directory to the kill ring. \
                 A prefix resolves symbolic links when possible.",
                copy_dir,
            ),
            (
                "dir.copy_full",
                "Copy the full paths of the marked entries or the entry at point to the kill ring. With \
                 no marks or entry, copy the listed directory's path. A prefix resolves symbolic links \
                 when possible.",
                copy_full,
            ),
        ],
    )
}
