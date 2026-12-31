// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::BufferId;
use ned_core::command::{Args, CmdResult, Invocation, StaticPlace};
use ned_core::menu;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use rustc_hash::FxHashMap;

use crate::buffer::{self, here};
use crate::listing::Entry;
use crate::marks::{self, MARKED};
use crate::ops::{self, Item, Kind, Op};

/// The menu's name (`ned.menu.define` in `runtime/lua/ned/keys/dir.lua`).
pub const MENU: &str = "dir.yank";

/// One operation per path, with all the listings that marked it.
struct Source {
    entry: Arc<Entry>,
    /// The queue clears these marks only after the operation succeeds.
    marks: Vec<(BufferId, Arc<str>)>,
}

fn marked_everywhere(ed: &Editor) -> Vec<Source> {
    let mut sources = Vec::new();
    let mut indices = FxHashMap::default();
    for (buf, _) in buffer::all(ed) {
        for entry in marks::marked_in(ed, buf, MARKED) {
            let index = *indices.entry(entry.path.clone()).or_insert_with(|| {
                sources.push(Source {
                    entry: entry.clone(),
                    marks: Vec::new(),
                });
                sources.len() - 1
            });
            sources[index].marks.push((buf, entry.key.clone()));
        }
    }
    sources
}

fn yank(cx: &mut Cx<'_>, inv: &Invocation, kind: Kind) -> CmdResult {
    let (buf, _) = here(cx, inv)?;
    let ed = cx.editor();
    let dir = buffer::state(ed, buf)
        .map(|d| d.root.clone())
        .ok_or_else(buffer::not_listing)?;
    let sources: Vec<_> = marked_everywhere(ed)
        .into_iter()
        .filter(|s| s.entry.path.parent() != Some(dir.as_path()))
        .collect();
    if sources.is_empty() {
        return Err(CmdError::user("No marked files in other directories"));
    }
    let items = sources
        .iter()
        .map(|s| Item {
            from: s.entry.path.clone(),
            to: Some(dir.join(s.entry.path.file_name().unwrap_or_default())),
        })
        .collect();
    let n = sources.len();
    let from = if kind == Kind::Move {
        let mut dirs: Vec<_> = sources.iter().filter_map(|s| s.entry.path.parent()).collect();
        dirs.sort_unstable();
        dirs.dedup();
        let names: Vec<_> = dirs.into_iter().map(ned_platform::path::shown).collect();
        format!(" from {}", names.join(", "))
    } else {
        String::new()
    };
    let label = format!(
        "{} {}{from} into {}",
        kind.verb(),
        if n == 1 {
            "1 file".to_owned()
        } else {
            format!("{n} files")
        },
        ned_platform::path::shown(&dir)
    );
    ops::enqueue(
        cx,
        Op {
            sources: sources.iter().map(|s| s.entry.clone()).collect(),
            unmark: sources.into_iter().map(|s| s.marks).collect(),
            // No window is given, to keep point on the current entry.
            ..Op::new(kind, items, Some(buf), label)
        },
    );
    Ok(())
}

fn yank_command(core: AsyncCx, inv: Invocation, kind: Kind) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { core.update(|cx| yank(cx, &inv, kind))? })
}

fn yank_copy(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    yank_command(core, inv, Kind::Copy)
}

fn yank_move(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    yank_command(core, inv, Kind::Move)
}

fn yank_symlink(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    yank_command(core, inv, Kind::Symlink)
}

fn yank_relative_symlink(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    yank_command(core, inv, Kind::RelativeSymlink)
}

fn yank_hardlink(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    yank_command(core, inv, Kind::Hardlink)
}

fn yank_menu(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        core.update(|cx| {
            here(cx, &inv)?;
            menu::open(cx, MENU)
        })?
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    buffer::define(
        reg,
        StaticPlace::States(&["menu:dir.yank"]),
        &[
            (
                "dir.yank_copy",
                "In a directory listing's yank menu (`dir.yank_menu`): copy the files marked in every listing here.",
                yank_copy,
            ),
            (
                "dir.yank_move",
                "In a directory listing's yank menu (`dir.yank_menu`): move the files marked in every listing here.",
                yank_move,
            ),
            (
                "dir.yank_symlink",
                "In a directory listing's yank menu (`dir.yank_menu`): symlink the files marked in every listing here.",
                yank_symlink,
            ),
            (
                "dir.yank_relative_symlink",
                "In a directory listing's yank menu (`dir.yank_menu`): symlink the files marked in every listing here, \
                 relatively.",
                yank_relative_symlink,
            ),
            (
                "dir.yank_hardlink",
                "In a directory listing's yank menu (`dir.yank_menu`): hardlink the files marked in every listing here.",
                yank_hardlink,
            ),
        ],
    )?;
    buffer::define(
        reg,
        StaticPlace::Modes(&["dir"]),
        &[(
            "dir.yank_menu",
            "In a directory listing (`dir.open`): copy, move or link the files marked in every listing here.",
            yank_menu,
        )],
    )
}
