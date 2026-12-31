// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Expanded directories share one listing. Expanding reads only the new directory. Folding reads none.

use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, defer_drop};
use ned_core::command::{Args, CmdResult, Invocation, StaticPlace};
use ned_core::list::Visit;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, Cx};

use crate::buffer::{self, Spot, entry_at, here, list_subtree, place_later, rerender, rewatch, state_mut};
use crate::listing::Entry;
use crate::preview;

/// Folding also drops marks inside the subtree.
pub(crate) fn fold(cx: &mut Cx<'_>, buf: BufferId, key: &str) -> bool {
    let Some(d) = state_mut(cx.editor(), buf) else {
        return false;
    };
    let inside = format!("{key}/");
    let before = d.subtrees.len();
    d.subtrees.retain(|(k, _)| &**k != key && !k.starts_with(&inside));
    if d.subtrees.len() == before {
        return false;
    }
    d.clear_marks_below(&[Arc::from(key)]);
    let tree = d.tree.keeping(|k| d.has_subtree(k));
    defer_drop(std::mem::replace(&mut d.tree, Arc::new(tree)));
    rewatch(cx, buf);
    rerender(cx, buf);
    true
}

fn current(cx: &mut Cx<'_>, inv: &Invocation) -> Result<(BufferId, Arc<Entry>), CmdError> {
    let (buf, at) = here(cx, inv)?;
    let (_, tag) = entry_at(cx.editor(), buf, at).ok_or_else(|| CmdError::user("No file on this line"))?;
    Ok((buf, Arc::clone(&tag.entry)))
}

fn toggle(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (buf, entry) = core.update(|cx| current(cx, &inv))??;
        if !entry.is_dir {
            return preview::visit_file(&core, entry.path.clone(), Visit::Preview).await;
        }
        if entry.is_dots() {
            return Err(CmdError::user("Cannot expand . or .."));
        }
        toggle_dir(&core, buf, &entry).await
    })
}

pub(crate) async fn toggle_dir(core: &AsyncCx, buf: BufferId, entry: &Entry) -> CmdResult {
    let folded = core.update(|cx| {
        if !buffer::state(cx.editor(), buf)
            .ok_or_else(buffer::not_listing)?
            .is_dir_listing()
        {
            return Err(CmdError::user("A file list has no subtrees"));
        }
        Ok(fold(cx, buf, &entry.key))
    })??;
    if !folded {
        expand(core, buf, entry).await?;
    }
    Ok(())
}

async fn expand(core: &AsyncCx, buf: BufferId, entry: &Entry) -> CmdResult {
    if core.update(|cx| start_expansion(cx, buf, entry))??
        && let Some(inv) = core.invocation().filter(|inv| inv.buffer == buf)
    {
        buffer::wait_for_rows(core, &inv, buf, inv.view, |ed| {
            buffer::state(ed, buf).is_some_and(|d| d.tree.subtrees.contains_key(&entry.key))
        })
        .await?;
    }
    Ok(())
}

/// Returns false if the subtree was already expanded.
fn start_expansion(cx: &mut Cx<'_>, buf: BufferId, entry: &Entry) -> Result<bool, CmdError> {
    let d = state_mut(cx.editor(), buf).ok_or_else(buffer::not_listing)?;
    if !d.is_dir_listing() {
        return Err(CmdError::user("A file list has no subdirectories"));
    }
    if d.has_subtree(&entry.key) {
        return Ok(false);
    }
    d.subtrees.push((Arc::clone(&entry.key), entry.path.clone()));
    rewatch(cx, buf);
    list_subtree(cx, buf, Arc::clone(&entry.key), entry.path.clone());
    Ok(true)
}

fn parent_key(entry: &Entry) -> Option<Arc<str>> {
    entry
        .key
        .rsplit_once('/')
        .map(|(parent, _)| Arc::<str>::from(parent))
        .filter(|_| entry.depth > 0)
}

fn insert_subdir(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (buf, entry) = core.update(|cx| current(cx, &inv))??;
        if !entry.is_dir || entry.is_dots() {
            return Err(CmdError::user(format!("Not a subdirectory: {}", entry.ls.name)));
        }
        expand(&core, buf, &entry).await
    })
}

fn hide_subdir(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (buf, entry) = core.update(|cx| current(cx, &inv))??;
        let dir = entry.is_dir && !entry.is_dots();
        if dir && core.update(|cx| fold(cx, buf, &entry.key))? {
            return Ok(());
        }
        if let Some(parent) = parent_key(&entry) {
            return core
                .update(|cx| close_parent(cx, &inv, buf, parent))
                .map_err(Into::into);
        }
        if !dir {
            return Err(CmdError::user("Not in an inserted subdirectory"));
        }
        expand(&core, buf, &entry).await
    })
}

fn close_parent(cx: &mut Cx<'_>, inv: &Invocation, buf: BufferId, parent: Arc<str>) {
    fold(cx, buf, &parent);
    place_later(cx, inv.view, buf, Spot::Entry(parent));
}

fn close(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        core.update(|cx| {
            let (buf, entry) = current(cx, &inv)?;
            let parent = parent_key(&entry).ok_or_else(|| CmdError::user("Not in a subtree"))?;
            close_parent(cx, &inv, buf, parent);
            Ok(())
        })?
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    buffer::define(
        reg,
        StaticPlace::Modes(&["dir"]),
        &[
            (
                "dir.subtree_toggle",
                "In a directory listing (`dir.open`): expand or fold the directory at point inline; on a file, show it.",
                toggle,
            ),
            (
                "dir.insert_subdir",
                "In a directory listing (`dir.open`): insert the directory at point into the listing, inline under its \
                 line.",
                insert_subdir,
            ),
            (
                "dir.hide_subdir",
                "In a directory listing (`dir.open`): hide the inserted subdirectory point is on or in; on another \
                 directory, insert it.",
                hide_subdir,
            ),
            (
                "dir.subtree_close",
                "In a directory listing (`dir.open`): go to the directory of this subtree and fold it.",
                close,
            ),
        ],
    )
}
