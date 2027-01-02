// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Marks for nonadjacent sections survive status refreshes by section identity.

use std::hash::{Hash, Hasher};

use ned_base::{BufferId, ItemKey, ViewId};
use ned_core::buffer::Buffer;
use ned_core::command::StaticPlace;
use ned_core::command::args::Args;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::section::{IdentityTable, SectionState};
use ned_core::{CmdError, CmdResult, CommandDef, Cx, Editor, Handler, Invocation};
use ned_git::RepoSnapshot;
use rustc_hash::{FxHashMap, FxHasher};

use crate::SyncRun;
use crate::sections::{self, HunkPart, SectionData, SectionTarget, What};
use crate::{selection, stash};

#[derive(Debug, Default)]
struct Marks {
    keys: FxHashMap<u64, Option<u64>>,
    /// Counts the changes, so the marks are drawn again.
    generation: u64,
}

pub(crate) fn generation(buffer: &Buffer) -> u64 {
    buffer.ext.get::<Marks>().map_or(0, |marks| marks.generation)
}

/// `git stash drop` refuses a rebase's autostash.
fn markable(what: &What) -> bool {
    match what {
        What::Untracked(_) | What::File { .. } | What::Hunk { .. } | What::Commit(_) => true,
        What::Stash(_) => stash::droppable(what),
        What::List(_) | What::Error => false,
    }
}

/// Stash numbers and hunk offsets can be reused after a refresh. Check the stash
/// commit or hunk contents before carrying a mark over.
pub(crate) fn witness(snapshot: &RepoSnapshot, what: &What) -> Option<u64> {
    let mut h = FxHasher::default();
    match *what {
        What::Stash(ref selector) => {
            let stash = snapshot.stashes.iter().find(|s| s.selector == **selector)?;
            stash.oid.hash(&mut h);
            stash.message.hash(&mut h);
        }
        What::Hunk {
            change,
            file,
            part: HunkPart::Hunk(hunk),
        } => {
            let file = sections::diff_of(snapshot, change)?.files.get(file)?;
            let hunk = file.hunks.get(hunk)?;
            let header = file.hunk_header(hunk).len();
            file.hunk_text(hunk).get(header..)?.hash(&mut h);
        }
        _ => return None,
    }
    Some(h.finish())
}

pub(crate) fn mark_of(ed: &Editor, b: BufferId, key: ItemKey) -> Option<SectionTarget> {
    let buffer = ed.buffers.get(b)?;
    let data = SectionData::of(ed, b, buffer.items.get(key)?)?;
    Some(SectionTarget {
        id: sections::identity(buffer, key)?,
        witness: witness(&data.snapshot, &data.what),
    })
}

pub(crate) fn any(ed: &Editor, b: BufferId) -> bool {
    ed.buffers
        .get(b)
        .and_then(|buffer| buffer.ext.get::<Marks>())
        .is_some_and(|marks| !marks.keys.is_empty())
}

/// A marked parent covers its descendants.
pub(crate) fn marked(ed: &Editor, b: BufferId) -> Vec<ItemKey> {
    let Some(buffer) = ed.buffers.get(b) else {
        return Vec::new();
    };
    let (Some(marks), Some(state)) = (buffer.ext.get::<Marks>(), buffer.ext.get::<SectionState>()) else {
        return Vec::new();
    };
    let table = state.table();
    let mut nodes: Vec<u32> = marks
        .keys
        .keys()
        .filter_map(|&key| table.find(key))
        .filter(|&node| !inside_marked(table, &marks.keys, node))
        .collect();
    // Nodes are numbered in position order.
    nodes.sort_unstable();
    nodes.into_iter().filter_map(|node| state.item_of(node)).collect()
}

fn standing_for(buffer: &Buffer, keys: Vec<ItemKey>, wanted: fn(&What) -> bool) -> Vec<(ItemKey, What)> {
    keys.into_iter()
        .filter_map(|key| Some((key, What::of(buffer.items.get(key)?)?.clone())))
        .filter(|(_, what)| wanted(what))
        .collect()
}

pub(crate) fn marked_of(ed: &Editor, b: BufferId, wanted: fn(&What) -> bool) -> Vec<(ItemKey, What)> {
    ed.buffers
        .get(b)
        .map_or_else(Vec::new, |buffer| standing_for(buffer, marked(ed, b), wanted))
}

/// Only marks the command accepts take precedence over the region.
pub(crate) fn chosen(
    ed: &Editor,
    b: BufferId,
    view: ViewId,
    wanted: fn(&What) -> bool,
) -> Vec<(ItemKey, What)> {
    let Some(buffer) = ed.buffers.get(b) else {
        return Vec::new();
    };
    let marked = marked_of(ed, b, wanted);
    if !marked.is_empty() {
        return marked;
    }
    ed.views
        .get(view)
        .and_then(|v| ned_core::select::active_region(&v.sels, v.sels.primary()))
        .and_then(|region| selection::headings(buffer, region))
        .map_or_else(Vec::new, |keys| standing_for(buffer, keys, wanted))
}

pub(crate) fn summary(ed: &Editor, b: BufferId) -> Option<String> {
    let buffer = ed.buffers.get(b)?;
    let mut counts = [("file", 0), ("hunk", 0), ("stash", 0), ("commit", 0)];
    for key in marked(ed, b) {
        let Some(what) = buffer.items.get(key).and_then(What::of) else {
            continue;
        };
        let slot = match what {
            What::Untracked(_) | What::File { .. } => 0,
            What::Hunk { .. } => 1,
            What::Stash(_) => 2,
            _ => 3,
        };
        counts[slot].1 += 1;
    }
    let parts: Vec<String> = counts
        .iter()
        .filter(|&&(_, n)| n > 0)
        .map(|&(noun, n)| match (n, noun) {
            (1, _) => format!("1 {noun}"),
            (_, "stash") => format!("{n} stashes"),
            _ => format!("{n} {noun}s"),
        })
        .collect();
    let (last, rest) = parts.split_last()?;
    Some(if rest.is_empty() {
        format!("{last} marked")
    } else {
        format!("{} and {last} marked", rest.join(", "))
    })
}

fn inside_marked(table: &IdentityTable, keys: &FxHashMap<u64, Option<u64>>, node: u32) -> bool {
    let mut at = table.get(node).and_then(|n| n.parent);
    while let Some(parent) = at.and_then(|i| table.get(i)) {
        if keys.contains_key(&parent.key) {
            return true;
        }
        at = parent.parent;
    }
    false
}

pub(crate) fn unmark(ed: &mut Editor, b: BufferId, keys: &[ItemKey]) {
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    let ids: Vec<u64> = keys
        .iter()
        .filter_map(|&key| sections::identity(buffer, key))
        .collect();
    unmark_ids(buffer, &ids);
}

/// Unmarks the sections by identity, even if a render replaced their items.
pub(crate) fn unmark_ids(buffer: &mut Buffer, ids: &[u64]) {
    if let Some(marks) = buffer.ext.get_mut::<Marks>() {
        let before = marks.keys.len();
        for id in ids {
            marks.keys.remove(id);
        }
        if marks.keys.len() != before {
            marks.generation += 1;
        }
    }
}

pub(crate) fn prune(ed: &mut Editor, b: BufferId) {
    let Some(buffer) = ed.buffers.get(b) else {
        return;
    };
    let gone: Vec<u64> = match (buffer.ext.get::<Marks>(), buffer.ext.get::<SectionState>()) {
        (Some(marks), Some(_)) => marks
            .keys
            .iter()
            .filter(|&(&id, &was)| {
                sections::section_item(buffer, id)
                    .and_then(|key| mark_of(ed, b, key))
                    .is_none_or(|now| now.witness != was)
            })
            .map(|(&id, _)| id)
            .collect(),
        _ => return,
    };
    if let Some(marks) = ed
        .buffers
        .get_mut(b)
        .and_then(|buffer| buffer.ext.get_mut::<Marks>())
        && !gone.is_empty()
    {
        marks.keys.retain(|key, _| !gone.contains(key));
        marks.generation += 1;
    }
}

fn set_marks(cx: &mut Cx<'_>, inv: &Invocation, mark: bool) -> CmdResult {
    let (b, p) = sections::point_in(cx, inv)?;
    let ed = cx.editor();
    let region = ed
        .views
        .get(inv.view)
        .and_then(|v| ned_core::select::active_region(&v.sels, v.sels.primary()));
    let buffer = ed.buffers.get(b).ok_or_else(|| CmdError::user("No buffer"))?;
    let state = buffer
        .ext
        .get::<SectionState>()
        .ok_or_else(|| CmdError::user("Nothing to mark here"))?;
    let selected = region.and_then(|region| selection::headings(buffer, region));
    let from_region = selected.is_some();
    let (keys, next) = match selected {
        Some(keys) => {
            let can_mark = |key: &ItemKey| buffer.items.get(*key).and_then(What::of).is_some_and(markable);
            (keys.into_iter().filter(can_mark).collect(), None)
        }
        None => {
            let key = selection::section_item_at(buffer, state, p)
                .filter(|&key| buffer.items.get(key).and_then(What::of).is_some_and(markable))
                .ok_or_else(|| CmdError::user("Nothing to mark here"))?;
            (vec![key], next_sibling(state, key))
        }
    };
    let ids: Vec<_> = keys.iter().filter_map(|&key| mark_of(ed, b, key)).collect();
    let buffer = ed.buffers.get_mut(b).ok_or_else(|| CmdError::user("No buffer"))?;
    let marks = buffer.ext.get_or_default::<Marks>();
    for SectionTarget { id, witness } in ids {
        if mark {
            marks.keys.insert(id, witness);
        } else {
            marks.keys.remove(&id);
        }
    }
    marks.generation += 1;
    if from_region {
        ned_core::select::ops::deactivate(ed, inv.view);
    }
    if let Some(next) = next {
        ned_core::list::grammar::goto_item(cx, inv.view, b, next);
    }
    Ok(())
}

fn next_sibling(state: &SectionState, key: ItemKey) -> Option<ItemKey> {
    let table = state.table();
    let node = table.get(state.node_of(key)?)?;
    let siblings = &table.get(node.parent?)?.children;
    state.item_of(*siblings.get(node.index as usize + 1)?)
}

fn unmark_all(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let (b, _) = sections::point_in(cx, inv)?;
    if let Some(marks) = cx
        .editor()
        .buffers
        .get_mut(b)
        .and_then(|buffer| buffer.ext.get_mut::<Marks>())
        .filter(|marks| !marks.keys.is_empty())
    {
        marks.keys.clear();
        marks.generation += 1;
    }
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let commands: [(&str, &str, SyncRun); 3] = [
        (
            "git.mark",
            "In git's status buffer (`git.status_dwim`): mark the section at point, a file, a hunk, a stash \
             or a commit, and move to the next one, as `\\<dir>\\[dir.mark]` does in a directory listing; with a selection, \
             mark the selected sections.\n\nStage, Unstage and Reverse act on marked files and hunks. \
             On a stash row, Discard uses `git.stash_drop`, which ignores file and hunk marks. Elsewhere, \
             Discard takes marked files and hunks first, then marked stashes if no files or hunks are marked.",
            |cx, inv, _| set_marks(cx, inv, true),
        ),
        (
            "git.unmark",
            "In git's status buffer (`git.status_dwim`): unmark the section at point and move to the \
             next one, as `\\<dir>\\[dir.unmark]` does in a directory listing; with a selection, unmark the selected \
             sections.",
            |cx, inv, _| set_marks(cx, inv, false),
        ),
        (
            "git.unmark_all",
            "In git's status buffer (`git.status_dwim`): unmark every marked section, as `\\<dir>\\[dir.unmark_all]` does in a \
             directory listing.",
            unmark_all,
        ),
    ];
    for (name, doc, run) in commands {
        reg.command(CommandDef::at(
            StaticPlace::Modes(&["git-status"]),
            name,
            doc,
            Handler::Sync(run),
        ))?;
    }
    Ok(())
}
