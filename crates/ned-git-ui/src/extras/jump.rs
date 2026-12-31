// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, Pos};
use ned_complete::session::{Choice, EmptyInput, SessionSpec, SortOrder, pick};
use ned_complete::source::{Candidate, Category, fixed::StaticSource};
use ned_core::command::Args;
use ned_core::keymap::resolve::KeyCtx;
use ned_core::list::index::Target;
use ned_core::prompt::Asker;
use ned_core::section::{Node, SectionState};
use ned_core::{AsyncCx, CmdError, CmdResult, Cx, Editor, Invocation};
use ned_text::Selection;
use rustc_hash::FxHashMap;

use super::JUMP_MENU;
use crate::menus::{self, choose, current_repository};
use crate::sections;
use crate::status::STATUS_MODE;
use crate::suffixes::KeyCondition;

pub(super) struct Jump {
    pub(super) command: &'static str,
    ty: &'static str,
    value: &'static str,
    heading: &'static str,
    pub(super) doc: &'static str,
}

pub(super) const JUMPS: [Jump; 12] = [
    Jump {
        command: "git.jump_to_stashes",
        ty: "stashes",
        value: "",
        heading: "Stashes",
        doc: "In the status buffer (`git.status_dwim`): jump to its section \"Stashes\".",
    },
    Jump {
        command: "git.jump_to_tracked",
        ty: "tracked",
        value: "",
        heading: "Tracked files",
        doc: "In the status buffer (`git.status_dwim`): jump to its section \"Tracked files\".",
    },
    Jump {
        command: "git.jump_to_untracked",
        ty: "untracked",
        value: "",
        heading: "Untracked files",
        doc: "In the status buffer (`git.status_dwim`): jump to its section \"Untracked files\".",
    },
    Jump {
        command: "git.jump_to_ignored",
        ty: "ignored",
        value: "",
        heading: "Ignored files",
        doc: "In the status buffer (`git.status_dwim`): jump to its section \"Ignored files\".",
    },
    Jump {
        command: "git.jump_to_unstaged",
        ty: "unstaged",
        value: "",
        heading: "Unstaged changes",
        doc: "In the status buffer (`git.status_dwim`): jump to its section \"Unstaged changes\".",
    },
    Jump {
        command: "git.jump_to_staged",
        ty: "staged",
        value: "",
        heading: "Staged changes",
        doc: "In the status buffer (`git.status_dwim`): jump to its section \"Staged changes\".",
    },
    Jump {
        command: "git.jump_to_unpulled_from_upstream",
        ty: "unpulled",
        value: "..@{upstream}",
        heading: "Unpulled from @{upstream}",
        doc: "In the status buffer (`git.status_dwim`): jump to its section \"Unpulled from @{upstream}\".",
    },
    Jump {
        command: "git.jump_to_unpulled_from_pushremote",
        ty: "unpulled",
        value: "..@{push}",
        heading: "Unpulled from <push-remote>",
        doc: "In the status buffer (`git.status_dwim`): jump to its section \"Unpulled from <push-remote>\".",
    },
    Jump {
        command: "git.jump_to_unpushed_to_upstream",
        ty: "unpushed",
        value: "@{upstream}..",
        heading: "Unpushed to @{upstream}",
        doc: "In the status buffer (`git.status_dwim`): jump to its section \"Unpushed to @{upstream}\".",
    },
    Jump {
        command: "git.jump_to_unpushed_to_pushremote",
        ty: "unpushed",
        value: "@{push}..",
        heading: "Unpushed to <push-remote>",
        doc: "In the status buffer (`git.status_dwim`): jump to its section \"Unpushed to <push-remote>\".",
    },
    Jump {
        command: "git.jump_to_assume_unchanged",
        ty: "assume-unchanged",
        value: "",
        heading: "Assume-unchanged files",
        doc: "In the status buffer (`git.status_dwim`): jump to its section \"Assume-unchanged files\".",
    },
    Jump {
        command: "git.jump_to_skip_worktree",
        ty: "skip-worktree",
        value: "",
        heading: "Skip-worktree files",
        doc: "In the status buffer (`git.status_dwim`): jump to its section \"Skip-worktree files\".",
    },
];

fn status_lacks<const I: usize>(k: &KeyCtx<'_>) -> bool {
    let jump = &JUMPS[I];
    let shows = k
        .editor()
        .buffers
        .get(k.buffer())
        .and_then(|buffer| buffer.ext.get::<SectionState>())
        .is_some_and(|state| {
            let table = state.table();
            table.get(0).is_some_and(|doc| {
                doc.children
                    .iter()
                    .filter_map(|&c| table.get(c))
                    .any(|n| &*n.ty == jump.ty && &*n.value == jump.value)
            })
        });
    !shows
}

/// Status omits tracked, ignored, assume-unchanged and skip-worktree lists.
fn status_file_lists(_: &KeyCtx<'_>) -> bool {
    false
}

/// The `status_lacks` indices must match the order of `JUMPS`.
pub(super) const JUMP_PREDICATES: [(&str, KeyCondition); 9] = [
    ("status_lacks_stashes", status_lacks::<0>),
    ("status_lacks_untracked", status_lacks::<2>),
    ("status_lacks_unstaged", status_lacks::<4>),
    ("status_lacks_staged", status_lacks::<5>),
    ("status_lacks_unpulled_from_upstream", status_lacks::<6>),
    ("status_lacks_unpulled_from_pushremote", status_lacks::<7>),
    ("status_lacks_unpushed_to_upstream", status_lacks::<8>),
    ("status_lacks_unpushed_to_pushremote", status_lacks::<9>),
    ("status_file_lists", status_file_lists),
];

pub(super) fn point_of(ed: &Editor, inv: &Invocation) -> Option<(BufferId, Pos)> {
    let view = ed.views.get(inv.view)?;
    Some((view.buffer, view.sels.primary().head))
}

fn jump_where(cx: &mut Cx<'_>, inv: &Invocation, wanted: impl Fn(&Node) -> bool) -> Result<bool, CmdError> {
    let ed = cx.editor();
    let Some((b, _)) = point_of(ed, inv) else {
        return Ok(false);
    };
    let found = ed.buffers.get(b).and_then(|buffer| {
        let state = buffer.ext.get::<SectionState>()?;
        let (node, _) = state.table().iter().find(|(_, n)| wanted(n))?;
        let item = state.item_of(node)?;
        Some(buffer.items.range(item)?.start)
    });
    let Some(start) = found else {
        return Ok(false);
    };
    if let Some(view) = ed.views.get_mut(inv.view) {
        let primary = view.sels.primary_index();
        view.sels.set(primary, Selection::at(start));
    }
    Ok(true)
}

pub(super) fn jump_command(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let name = cx
        .editor()
        .reg
        .commands
        .get(inv.command)
        .map(|c| Arc::clone(&c.name))
        .ok_or_else(|| CmdError::user("Unknown jump"))?;
    let target = JUMPS
        .iter()
        .find(|j| j.command == &*name)
        .ok_or_else(|| CmdError::user("Unknown jump"))?;
    let top_level = |n: &Node| n.depth == 1 && &*n.ty == target.ty && &*n.value == target.value;
    if !jump_where(cx, inv, top_level)? {
        cx.editor()
            .message(format!("Section \"{}\" wasn't found", target.heading));
    }
    Ok(())
}

/// A file can appear in both staged and unstaged changes. Include the parent
/// heading to distinguish duplicate choices.
pub(crate) fn section_headings(ed: &Editor, b: BufferId) -> Vec<(String, u64, Option<Pos>)> {
    let Some(buffer) = ed.buffers.get(b) else {
        return Vec::new();
    };
    let Some(state) = buffer.ext.get::<SectionState>() else {
        return Vec::new();
    };
    let text = buffer.text();
    let table = state.table();
    let heading = |n: &Node| text.slice(n.heading.clone()).to_cow().trim_end().to_owned();
    let start = |i: u32| {
        let key = state.item_of(i)?;
        buffer.items.range(key).map(|r| r.start)
    };
    let mut entries: Vec<(String, u64, Option<Pos>, Option<u32>)> = table
        .iter()
        .filter(|(_, n)| (1..=2).contains(&n.depth) && !n.heading.is_empty())
        .map(|(i, n)| (heading(n), n.key, start(i), n.parent))
        .collect();
    let mut seen: FxHashMap<String, usize> = FxHashMap::default();
    for (label, ..) in &entries {
        *seen.entry(label.clone()).or_default() += 1;
    }
    for (label, _, _, parent) in &mut entries {
        let parent = parent.and_then(|p| table.get(p)).filter(|p| p.depth >= 1);
        if let Some(parent) = parent
            && seen.get(label.as_str()).is_some_and(|n| *n > 1)
        {
            *label = format!("{label} ({})", heading(parent));
        }
    }
    entries
        .into_iter()
        .map(|(label, key, at, _)| (label, key, at))
        .collect()
}

pub(super) async fn jump_to_section(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let headings = core.read(|r| {
        let ed = r.editor();
        point_of(ed, &inv).map_or_else(Vec::new, |(b, _)| section_headings(ed, b))
    })?;
    let names: Vec<String> = headings.iter().map(|(h, ..)| h.clone()).collect();
    let picked = choose(&core, &inv, "Jump to", &names, None, true).await?;
    let key = headings
        .into_iter()
        .find_map(|(h, key, _)| (h == picked).then_some(key))
        .ok_or_else(|| CmdError::user("No such section"))?;
    // The buffer may have been redrawn. Find the section by identity.
    if !core.update(|cx| jump_where(cx, &inv, |n| n.key == key))?? {
        return Err(CmdError::user("No such section"));
    }
    Ok(())
}

pub(super) async fn status_jump(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let in_status = core.read(|r| {
        let ed = r.editor();
        let status = ned_core::mode::named(ed, STATUS_MODE);
        point_of(ed, &inv)
            .and_then(|(b, _)| ed.buffers.get(b))
            .is_some_and(|buffer| Some(buffer.major) == status)
    })?;
    if !in_status {
        return Err(CmdError::user("Not in a status buffer"));
    }
    menus::open(&core, &inv, JUMP_MENU).await
}

pub(super) async fn display_repository_buffer(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = current_repository(&core, &inv).await?;
    let candidates = core.read(|r| {
        let ed = r.editor();
        let held = ned_core::space::filter(ed, inv.frame);
        ned_core::view::history::by_recency(ed, inv.view)
            .into_iter()
            .filter(|&id| {
                id != inv.buffer
                    && held.is_none_or(|set| set.contains(&id))
                    && sections::ui_buffer(ed, id).is_some_and(|b| b.repo().same(&repo))
            })
            .filter_map(|id| {
                Some(Candidate::new(ed.buffers.get(id)?.name().clone()).with_target(Target::Buffer(id)))
            })
            .collect::<Vec<_>>()
    })?;
    if candidates.is_empty() {
        return Err(CmdError::user("No other git buffer of this repository"));
    }
    let source = StaticSource::new("repository-buffers", Category::Buffer, candidates);
    let spec = SessionSpec {
        require_match: true,
        empty_input: EmptyInput::First,
        sort: SortOrder::Store,
        ..SessionSpec::new("Display git buffer: ", Rc::new(source))
    };
    let Choice::Candidate(Candidate {
        target: Some(Target::Buffer(b)),
        ..
    }) = pick(&core, Asker::of(&inv), spec).await?
    else {
        return Err(CmdError::user("No such buffer"));
    };
    core.update(|cx| sections::show(cx, b).map(drop))?
}
