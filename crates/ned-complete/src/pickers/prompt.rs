// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Picker prompt commands. Shell prompts must reopen through their own commands
//! when changing directories.

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{CommandId, KeymapId, PromptId, ViewId};
use ned_core::command::{Args, CmdResult, Initial, Invocation, InvokeOrigin, StaticPlace};
use ned_core::keymap::map::Binding;
use ned_core::keymap::resolve::active_maps;
use ned_core::project::root::{find_root, normalize};
use ned_core::prompt::Asker;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, Editor};
use ned_display::{FnKey, Key, KeyCode, Mods};

use super::{fd, locate, rg, symbols};
use crate::session::{self, Choice, SESSION_MAP, SessionInfo, SessionSpec, SortOrder, with_session};
use crate::source::fixed::StaticSource;
use crate::source::{Candidate, Category};
use crate::{input, pivot};

pub const SEARCH_MAP: &str = "picker:file-search";

pub const NARROW_MAP: &str = "picker-sources";

const NARROW_KEYS_MAP: &str = "picker-sources-prefix";

const DELETE_BACKWARD: &str = "edit.delete_backward_char";

fn prompt_session(ed: &Editor, inv: &Invocation) -> Option<(PromptId, SessionInfo)> {
    let prompt = session::prompt_of(ed, inv)?;
    Some((prompt, session::session(ed, prompt)?))
}

fn search_session(
    core: &AsyncCx,
    inv: &Invocation,
    pickers: &[&str],
) -> Result<(PromptId, SessionInfo), CmdError> {
    match core.read(|r| prompt_session(r.editor(), inv))? {
        Some((prompt, info)) if info.picker.as_deref().is_some_and(|name| pickers.contains(&name)) => {
            Ok((prompt, info))
        }
        Some(_) => {
            let (last, rest) = pickers.split_last().unwrap_or((&"", &[]));
            let names = match rest {
                [] => (*last).to_owned(),
                _ => format!("{} or {last}", rest.join(", ")),
            };
            Err(CmdError::user(format!("Not in an {names} search")))
        }
        None => Err(CmdError::user("No directory pivot for this prompt")),
    }
}

fn pivot_dirs(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (prompt, info) = search_session(&core, &inv, &[fd::NAME, rg::NAME, locate::NAME])?;
        let dirs = fd::read_dirs(&core, &inv).await?;
        let picker = match info.picker.as_deref() {
            Some(rg::NAME) => rg::NAME,
            Some(locate::NAME) => locate::NAME,
            _ => fd::NAME,
        };
        core.update(|cx| {
            let ed = cx.editor();
            let origin = ed.prompts.get(prompt).map(|p| p.origin).unwrap_or(inv.view);
            // Hits are named relative to the common directory of all search roots.
            let at = super::common_dir(&dirs);
            super::search_several(ed, origin, picker, dirs);
            let pivoted = pivot::pivot_dir(cx, prompt, at);
            if pivoted.is_err() {
                // A later search must not inherit these directories.
                super::forget_several(cx.editor(), origin, picker);
            }
            pivoted
        })?
    })
}

fn pivot_root(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (prompt, info) = search_session(&core, &inv, &[fd::NAME, rg::NAME])?;
        let origin = core.read(|r| origin_dir(r.editor(), prompt))?.unwrap_or_default();
        let root = find_root(&core, &origin).await?.map(|r| normalize(&r.dir));
        let at = normalize(&info.dir);
        let dir = match &root {
            Some(root) if *root != at => root.clone(),
            _ => normalize(&origin),
        };
        if dir == at {
            let why = if root.is_some() {
                "Already at the project root"
            } else {
                "Not in a project"
            };
            return Err(CmdError::user(why));
        }
        core.update(|cx| pivot::pivot_dir(cx, prompt, dir))?
    })
}

fn origin_dir(ed: &Editor, prompt: PromptId) -> Option<PathBuf> {
    let origin = ed.prompts.get(prompt)?.origin;
    let view = ed.views.get(origin)?;
    Some(view.directory(ed.buffers.get(view.buffer)?).to_owned())
}

fn narrow_delete(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let back = core.read(|r| {
            let ed = r.editor();
            let (prompt, info) = prompt_session(ed, &inv)?;
            let empty = ned_core::prompt::buffer::input(ed, prompt).is_some_and(|i| i.is_empty());
            let refined = info.frozen.is_some() || info.kept_filter.is_some();
            (empty && (refined || info.narrow.is_some())).then_some((prompt, info))
        })?;
        if let Some((prompt, info)) = back {
            if info.frozen.is_some() || info.kept_filter.is_some() {
                core.update(|cx| with_session(cx, info.id, |cx, s| s.thaw(cx)))?;
                return Ok(());
            }
            return core.update(|cx| session::set_narrow(cx, prompt, None))?;
        }
        let command = core
            .read(|r| backspace_below(r.editor(), inv.view, inv.command))?
            .ok_or_else(|| CmdError::user("<backspace> is undefined"))?;
        ned_core::command::dispatch::run_nested(&core, &inv, command, InvokeOrigin::Key, None).await
    })
}

/// Skip the narrowing map and bindings to `itself` to avoid recursion.
fn backspace_below(ed: &Editor, view: ViewId, itself: CommandId) -> Option<CommandId> {
    let keys = [
        Key::new(KeyCode::Fn(FnKey::Backspace), Mods::empty()),
        Key::char('\u{7f}'),
    ];
    let named = [ned_core::prompt::buffer::PROMPT_MAP, "global"]
        .into_iter()
        .filter_map(|name| ed.reg.keymaps.id(name));
    let maps: Vec<KeymapId> = active_maps(ed, view).into_iter().chain(named).collect();
    let narrow = ed.reg.keymaps.id(NARROW_MAP);
    let below = keys.iter().find_map(|&key| {
        maps.iter().find_map(|&map| {
            let mut seen: HashSet<KeymapId> = narrow.into_iter().collect();
            bound_in(ed, map, key, itself, &mut seen)
        })
    });
    below.or_else(|| ed.reg.commands.id(DELETE_BACKWARD))
}

fn bound_in(
    ed: &Editor,
    map: KeymapId,
    key: Key,
    itself: CommandId,
    seen: &mut HashSet<KeymapId>,
) -> Option<CommandId> {
    if !seen.insert(map) {
        return None;
    }
    let km = ed.reg.keymaps.get(map)?;
    if let Some(Binding::Command(call)) = km.lookup(key)
        && let Some(command) = ed.reg.commands.id(&call.name)
        && command != itself
    {
        return Some(command);
    }
    km.parents
        .iter()
        .find_map(|&parent| bound_in(ed, parent, key, itself, seen))
}

fn narrow(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let key = match inv.keys.keys().last().map(|k| (k.code(), k.mods())) {
            Some((KeyCode::Char(c), mods)) if mods.is_empty() => Some(c),
            _ => None,
        };
        let prompt = core
            .read(|r| prompt_session(r.editor(), &inv).map(|(p, _)| p))?
            .ok_or_else(session::no_session)?;
        core.update(|cx| session::set_narrow(cx, prompt, key))?
    })
}

fn history_of(info: &SessionInfo) -> Arc<str> {
    use ned_core::prompt::history;
    let named = match info.picker.as_deref() {
        Some(fd::NAME) => Some(fd::HISTORY),
        Some(rg::NAME) => Some(rg::HISTORY),
        Some(symbols::NAME) => Some(symbols::HISTORY),
        _ => None,
    };
    let by_category = match info.category {
        Category::File | Category::Directory => history::FILES,
        Category::Buffer => history::BUFFERS,
        Category::Command => history::COMMANDS,
        _ => history::MINIBUFFER,
    };
    Arc::from(named.unwrap_or(by_category))
}

fn history_pick(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (prompt, name, input, typed) = core
            .read(|r| {
                let ed = r.editor();
                let prompt = session::prompt_of(ed, &inv)?;
                let name = ned_core::prompt::buffer::history(ed, prompt).unwrap_or_else(|| {
                    session::session(ed, prompt).map_or_else(
                        || Arc::from(ned_core::prompt::history::MINIBUFFER),
                        |info| history_of(&info),
                    )
                });
                // Masked input would search for literal asterisks.
                let input = (!ned_core::prompt::buffer::is_secret(ed, prompt))
                    .then(|| ned_core::prompt::buffer::input(ed, prompt))
                    .flatten()
                    .filter(|input| !input.is_empty());
                // Typing in the parent prompt also reveals results in the history picker.
                let typed = input
                    .as_deref()
                    .is_some_and(|input| session::typed_input(ed, prompt, input));
                Some((prompt, name, input, typed))
            })?
            .ok_or_else(|| CmdError::user("Not in a prompt"))?;
        // Use the same history view as `prompt.history_previous` when the prompt provides one.
        let keys = ned_core::prompt::history::ready(&core, &inv, prompt).await?;
        let listed = core
            .read(|r| ned_core::prompt::buffer::history_entries(r.editor(), &r.services().store, prompt))?;
        let values: Vec<Arc<str>> = match listed {
            Some(values) => values,
            None => core
                .services()
                .store
                .history(&name)
                .into_iter()
                .map(|entry| entry.value)
                .collect(),
        };
        let mut seen = HashSet::new();
        // `query › filter` is for display only. Restore the original entry from the key.
        let entries: Vec<Candidate> = values
            .into_iter()
            .filter(|value| seen.insert(Arc::clone(value)))
            .map(|value| match input::shown(&value) {
                Cow::Owned(shown) => Candidate::new(shown).with_key(value),
                Cow::Borrowed(_) => Candidate::new(value),
            })
            .collect();
        if entries.is_empty() {
            if let Some(keys) = keys {
                keys.resume_text();
            }
            return Err(CmdError::user("History is empty"));
        }
        if let Some(keys) = keys {
            keys.opened();
        }
        let source = StaticSource::new("history", Category::Text, entries);
        let spec = SessionSpec {
            sort: SortOrder::Store,
            require_match: true,
            initial: input.map_or(Initial::Empty, |input| Initial::Text(Arc::from(input))),
            typed_initial: typed,
            ..SessionSpec::new("History: ", Rc::new(source))
        };
        let text = match session::pick(&core, Asker::of(&inv), spec).await? {
            Choice::Candidate(candidate) => candidate.key.unwrap_or(candidate.text),
            Choice::Input(text) => text,
        };
        core.update(|cx| match session::set_whole_input(cx, prompt, &text) {
            Some(()) => Ok(()),
            None => ned_core::prompt::buffer::set_input(cx, prompt, &text)
                .map_err(|err| CmdError::user(err.to_string())),
        })?
    })
}

fn refine(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        core.update(|cx| {
            let (_, info) = prompt_session(cx.editor(), &inv).ok_or_else(session::no_session)?;
            with_session(cx, info.id, |cx, s| s.refine(cx)).ok_or_else(session::no_session)?
        })?
    })
}

/// Narrowing keys must take precedence over the prompt map.
fn install_parent(reg: &mut Registrar<'_>) {
    let (map, narrow) = (reg.keymap(SESSION_MAP), reg.keymap(NARROW_MAP));
    let unit = reg.unit();
    let ed = reg.editor();
    let Some(km) = ed.reg.keymaps.get_mut(map) else {
        return;
    };
    if km.parents.contains(&narrow) {
        return;
    }
    km.parents.insert(0, narrow);
    ed.units.record(
        unit,
        Box::new(move |cx| {
            if let Some(km) = cx.editor().reg.keymaps.get_mut(map) {
                km.parents.retain(|p| *p != narrow);
            }
        }),
    );
}

/// The pickers that search files on disk, and the situation a command names for each.
const FILE_SEARCHES: [(&str, &str); 3] = [
    (super::fd::NAME, "find-files"),
    (super::rg::NAME, "search-in-files"),
    (super::locate::NAME, "locate-files"),
];

pub(super) fn situation(picker: &str) -> Option<&'static str> {
    FILE_SEARCHES
        .iter()
        .find(|(name, _)| *name == picker)
        .map(|(_, situation)| *situation)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    for (_, situation) in FILE_SEARCHES {
        ned_core::keymap::places::define_situation(reg, situation);
    }
    super::command_in(
        reg,
        StaticPlace::States(&["find-files", "search-in-files", "locate-files"]),
        "prompt.pivot_dirs",
        "In an fd, rg or locate search prompt (`file.find_project`, `grep.project`, `file.locate`): run it \
         again over other directories, read comma separated.",
        pivot_dirs,
    )?;
    super::command_in(
        reg,
        StaticPlace::States(&["find-files", "search-in-files"]),
        "prompt.pivot_root",
        "In an fd or rg search prompt (`file.find_project`, `grep.project`): run it again at the project \
         root, or back where it started.",
        pivot_root,
    )?;
    super::command_in(
        reg,
        StaticPlace::States(&[NARROW_MAP, SEARCH_MAP]),
        "prompt.narrow_delete",
        "In a picker that narrows or refines (such as `buffer.switch` or `file.find_project`): thaw a \
         refined search's query, drop its kept filter or widen on an empty input; otherwise delete backward.",
        narrow_delete,
    )?;
    super::command_in(
        reg,
        StaticPlace::States(&[SEARCH_MAP]),
        "prompt.refine",
        "In an fd, rg or locate search prompt (`file.find_project`, `grep.project`, `file.locate`): freeze \
         its query and filter its results in ned; on a frozen query, edit it.",
        refine,
    )?;
    super::command_in(
        reg,
        StaticPlace::Internal,
        "prompt.narrow",
        "In a picker of several sources (such as `buffer.switch`): narrow the candidates to the source of \
         the key typed after \\<picker-sources-prefix>\\[prompt.narrow]; that key again widens.",
        narrow,
    )?;
    super::command_in(
        reg,
        StaticPlace::States(&[ned_core::prompt::buffer::PROMPT_MAP]),
        "prompt.history_pick",
        "In a prompt (such as `\\[command.execute]`): replace the prompt's input with an entry of its history.",
        history_pick,
    )?;
    // The maps' keys are in `runtime/lua/ned/keys/prompt.lua`.
    reg.keymap(NARROW_KEYS_MAP);
    reg.keymap(NARROW_MAP);
    install_parent(reg);
    session::child_map(reg, SEARCH_MAP, SESSION_MAP);
    Ok(())
}
