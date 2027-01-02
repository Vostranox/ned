// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Marks follow entry keys across refreshes. Omitted or narrowed-out entries keep their marks
//! but file operations skip them.
//! `.` and `..` are never marked or used as file operation targets.

use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, ItemKey, Pos, ViewId};
use ned_core::command::{Args, CmdResult, Invocation, Prefix, StaticPlace};
use ned_core::editor::Affected;
use ned_core::list::Item;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_text::RegionState;

use crate::buffer::{self, Tag, entries, goto_name, here, state, state_mut};
use crate::listing::Entry;

pub const MARKED: char = '*';

pub const FLAGGED: char = 'D';

pub const COPIED: char = 'C';

struct Targets {
    buf: BufferId,
    keys: Vec<ItemKey>,
    next: Option<ItemKey>,
}

/// A region takes precedence. Zero takes just the current file, a negative count the previous files.
fn targets(cx: &mut Cx<'_>, inv: &Invocation) -> Result<Targets, CmdError> {
    let (buf, at) = here(cx, inv)?;
    let ed = cx.editor();
    let region = active_region(ed, inv.view);
    if region.is_some()
        && let Some(v) = ed.views.get_mut(inv.view)
    {
        v.sels.set_region(RegionState::Inactive);
    }
    let ed = cx.editor();
    let items = &ed.buffers.get(buf).ok_or_else(buffer::not_listing)?.items;
    let entry = |_: ItemKey, item: &Item| item.payload.is_some();
    let mut keys = Vec::new();
    let next = if let Some(region) = region {
        let end = region.end.max(region.start + 1);
        let mut key = items
            .at(region.start)
            .filter(|&k| items.get(k).is_some_and(|i| entry(k, i)))
            .or_else(|| items.next_after(region.start, entry));
        while let Some(k) = key.filter(|&k| items.range(k).is_some_and(|r| r.start < end)) {
            keys.push(k);
            key = items.following(k, entry);
        }
        key
    } else {
        let here = items
            .at(at)
            .filter(|&k| items.get(k).is_some_and(|i| entry(k, i)))
            .ok_or_else(|| CmdError::user("No file on this line"))?;
        let n = inv.prefix.numeric();
        let count = usize::try_from(n.unsigned_abs()).unwrap_or(usize::MAX).max(1);
        let mut key = Some(here);
        if n >= 0 {
            while let Some(k) = key.filter(|_| keys.len() < count) {
                keys.push(k);
                key = items.following(k, entry);
            }
            key
        } else {
            while let Some(k) = key
                .and_then(|k| items.preceding(k, entry))
                .filter(|_| keys.len() < count)
            {
                keys.push(k);
                key = Some(k);
            }
            keys.last().copied()
        }
    };
    Ok(Targets { buf, keys, next })
}

fn active_region(ed: &Editor, view: ViewId) -> Option<std::ops::Range<Pos>> {
    let v = ed.views.get(view)?;
    if !v.sels.region.is_active() {
        return None;
    }
    v.sels.region(v.sels.primary_index())
}

pub(crate) fn set_marks(ed: &mut Editor, buf: BufferId, tags: &[Arc<Tag>], mark: Option<char>) -> usize {
    let Some(d) = state_mut(ed, buf) else {
        return 0;
    };
    let mut changed = 0;
    for tag in tags.iter().filter(|t| !t.entry.is_dots()) {
        changed += usize::from(d.set_mark(&tag.entry.key, mark));
    }
    changed
}

fn mark_command(core: AsyncCx, inv: Invocation, mark: Option<char>) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        core.update(|cx| {
            let Targets { buf, keys, next } = targets(cx, &inv)?;
            let mut changed = Affected::default();
            for key in keys {
                if let Some(tag) = buffer::tag_of(cx.editor(), buf, key)
                    && set_marks(cx.editor(), buf, &[tag], mark) > 0
                {
                    changed.insert(key);
                }
            }
            buffer::draw_marks(cx, buf, changed)?;
            if let Some(next) = next {
                goto_name(cx.editor(), inv.view, buf, next);
            }
            Ok(())
        })?
    })
}

fn mark(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    mark_command(core, inv, Some(MARKED))
}

fn unmark(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    mark_command(core, inv, None)
}

fn flag(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    mark_command(core, inv, Some(FLAGGED))
}

/// A filter takes effect before the replacement rows are drawn.
fn visible(d: &buffer::DirState) -> impl Fn(&Entry) -> bool + use<> {
    let shown = d.narrowing();
    let revealed = d.revealed.clone();
    let omit = d.omit.clone();
    move |e| {
        (revealed.as_ref() == Some(&e.key) || shown.as_ref().is_none_or(|p| p.is_match(&e.ls.name)))
            && omit.as_ref().is_none_or(|o| !o.hides(e))
    }
}

fn toggle(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        core.update(|cx| {
            let (buf, _) = here(cx, &inv)?;
            let ed = cx.editor();
            let shown = entries(ed, buf);
            let mut changed = Affected::default();
            let d = state_mut(ed, buf).ok_or_else(buffer::not_listing)?;
            let visible = visible(d);
            for (key, _, tag) in shown
                .into_iter()
                .filter(|(_, _, t)| !t.entry.is_dots() && visible(&t.entry))
            {
                match d.mark(&tag.entry.key) {
                    Some(MARKED) => {
                        d.set_mark(&tag.entry.key, None);
                    }
                    None => {
                        d.set_mark(&tag.entry.key, Some(MARKED));
                    }
                    Some(_) => continue,
                }
                changed.insert(key);
            }
            buffer::draw_marks(cx, buf, changed)
        })?
    })
}

fn unmark_all(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        core.update(|cx| {
            let (buf, _) = here(cx, &inv)?;
            let ed = cx.editor();
            let d = state(ed, buf).ok_or_else(buffer::not_listing)?;
            let changed = Affected::Keys(
                entries(ed, buf)
                    .into_iter()
                    .filter(|(_, _, t)| d.mark(&t.entry.key).is_some())
                    .map(|(key, _, _)| key)
                    .collect(),
            );
            let n = state_mut(ed, buf).ok_or_else(buffer::not_listing)?.clear_marks();
            ed.message(match n {
                1 => "1 mark removed".to_owned(),
                n => format!("{n} marks removed"),
            });
            buffer::draw_marks(cx, buf, changed)
        })?
    })
}

fn mark_where(cx: &mut Cx<'_>, inv: &Invocation, what: &str, keep: impl Fn(&Entry) -> bool) -> CmdResult {
    let (buf, _) = here(cx, inv)?;
    let ed = cx.editor();
    let shown = entries(ed, buf);
    let visible = visible(state(ed, buf).ok_or_else(buffer::not_listing)?);
    let unmark = matches!(inv.prefix, Prefix::Universal(_));
    let mut n = 0;
    let mut changed = Affected::default();
    for (key, _, tag) in shown {
        if visible(&tag.entry)
            && keep(&tag.entry)
            && set_marks(ed, buf, &[tag], (!unmark).then_some(MARKED)) > 0
        {
            changed.insert(key);
            n += 1;
        }
    }
    ed.message(mark_message(n, what, unmark));
    buffer::draw_marks(cx, buf, changed)
}

fn mark_directories(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        core.update(|cx| mark_where(cx, &inv, "directory file", |e| e.is_dir && !e.is_link()))?
    })
}

fn mark_symlinks(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { core.update(|cx| mark_where(cx, &inv, "symbolic link", Entry::is_link))? })
}

fn mark_regexp(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        core.update(|cx| here(cx, &inv).map(drop))??;
        let unmark = matches!(inv.prefix, Prefix::Universal(_));
        let label = if unmark {
            "Unmark files (regexp): "
        } else {
            "Mark files (regexp): "
        };
        let (_, matcher) = crate::regexp::read_regexp(&core, &inv, label).await?;
        core.update(|cx| {
            mark_where(cx, &inv, "matching file", |e| {
                matcher.is_match(e.ls.name.as_bytes()).unwrap_or(false)
            })
        })?
    })
}

/// Visible `*` entries in display order, or the file at point.
pub(crate) fn chosen(cx: &mut Cx<'_>, inv: &Invocation) -> Result<(BufferId, Vec<Arc<Entry>>), CmdError> {
    let (buf, at) = here(cx, inv)?;
    let ed = cx.editor();
    let marked = marked_in(ed, buf, MARKED);
    if !marked.is_empty() {
        return Ok((buf, marked));
    }
    let entry = buffer::entry_at(ed, buf, at)
        .map(|(_, t)| Arc::clone(&t.entry))
        .filter(|e| !e.is_dots())
        .ok_or_else(|| CmdError::user("No file on this line"))?;
    Ok((buf, vec![entry]))
}

pub(crate) fn marked_in(ed: &Editor, buf: BufferId, mark: char) -> Vec<Arc<Entry>> {
    let Some(d) = state(ed, buf).filter(|d| d.marks().values().any(|m| *m == mark)) else {
        return Vec::new();
    };
    let visible = visible(d);
    d.tree
        .walk()
        .into_iter()
        .filter(|(e, _)| d.mark(&e.key) == Some(mark) && d.actionable(e))
        .filter(|(e, _)| visible(e))
        .map(|(e, _)| Arc::clone(e))
        .collect()
}

pub(crate) fn mark_message(n: usize, what: &str, unmark: bool) -> String {
    let s = if n == 1 { "" } else { "s" };
    let un = if unmark { "un" } else { "" };
    format!("{n} {what}{s} {un}marked")
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    buffer::define(
        reg,
        StaticPlace::Modes(&["dir"]),
        &[
            (
                "dir.mark",
                "In a directory listing (`dir.open`): mark the file at point (or the region's files) and move on.",
                mark,
            ),
            (
                "dir.unmark",
                "In a directory listing (`dir.open`): unmark the file at point (or the region's files) and move on.",
                unmark,
            ),
            (
                "dir.flag_delete",
                "Flag the entry at point or the entries in the region for deletion and move on. \
                 Use \\<dir>\\[dir.do_flagged_delete] to review and confirm deletion.",
                flag,
            ),
            (
                "dir.toggle_marks",
                "Toggle marks on visible entries. Deletion flags and other special marks stay in place.",
                toggle,
            ),
            (
                "dir.unmark_all",
                "In a directory listing (`dir.open`): remove every mark and flag.",
                unmark_all,
            ),
            (
                "dir.mark_regexp",
                "In a directory listing (`dir.open`): mark the files whose names match a regexp; \\[prefix.universal] unmarks.",
                mark_regexp,
            ),
            (
                "dir.mark_directories",
                "Mark visible directories, skipping symbolic links. With \\[prefix.universal], unmark them.",
                mark_directories,
            ),
            (
                "dir.mark_symlinks",
                "In a directory listing (`dir.open`): mark the symbolic links; \\[prefix.universal] unmarks.",
                mark_symlinks,
            ),
        ],
    )
}
