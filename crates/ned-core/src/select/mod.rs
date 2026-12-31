// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

pub mod each;
pub mod goal;
pub mod marks;
pub mod ops;
pub mod rect;
pub mod shape;

use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, CommandId, ViewId};
use rustc_hash::FxHashSet;

pub use self::each::{
    MANY_SELECTIONS, ScriptSel, SelCx, add_selections, confirm_many, delete_selections, run_each,
    run_each_script, script_selection, with_script_selection,
};
pub use self::marks::{GlobalMarkRing, MarkRing};
pub use self::ops::{active_region, region_or_mark};

use crate::command::{CmdError, CmdFlags};
use crate::cx::Cx;
use crate::editor::Editor;
use crate::option::{OptType, store};
use crate::registry::{RegisterError, Registrar};
use crate::value::Value;

crate::declare_options! {
    /// Collapse selections with horizontal arrows and plain clicks. Shift extends a mouse selection.
    pub COLLAPSE_SELECTION: bool = "editing.collapse_selection", default false, scopes GLOBAL;
    /// Select the text crossed by a listed motion in normal or modeless text buffers.
    /// Each plain step selects from point. Shift or an explicit mark extends the region.
    pub SELECT_ON_MOVE: bool = "editing.select_on_move", default false, scopes GLOBAL, flags PERSIST;
    /// Motions that select text when editing.select_on_move is on. Use command names, including
    /// Lua motions declared with shift_select. An empty list turns selection off for every motion.
    pub SELECT_ON_MOVE_COMMANDS: Vec<Arc<str>> = "editing.select_on_move_commands",
        default [
            "move.word_forward", "move.word_backward",
            "move.word_next_start", "move.word_next_end",
            "move.word_previous_start", "move.word_previous_end",
            "move.big_word_next_start", "move.big_word_next_end",
            "move.big_word_previous_start", "move.big_word_previous_end",
        ].into_iter().map(Arc::from).collect(),
        scopes GLOBAL, flags PERSIST, type OptType::List(Box::new(OptType::Command)),
        example vec![Arc::from("move.word_forward")], apply check_motions;
}

fn motion_id(ed: &Editor, name: &str) -> Option<CommandId> {
    let id = ed.reg.commands.id(name)?;
    let flags = ed.reg.commands.get(id)?.flags;
    (flags.contains(CmdFlags::SHIFT_SELECT) && !flags.contains(CmdFlags::PLACEHOLDER)).then_some(id)
}

fn check_motions(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(Value::List(names)) = args.first() {
        for name in names.iter().filter_map(Value::as_str) {
            if motion_id(cx.editor(), name).is_none() {
                return Err(CmdError::user(format!(
                    "Expected a registered shift_select motion, got {name:?}"
                )));
            }
        }
    }
    Ok(Value::Nil)
}

/// Resolved IDs for one effective option value and command registry revision.
struct Motions {
    names: Rc<[Value]>,
    revision: u64,
    ids: FxHashSet<CommandId>,
}

fn listed_motion(ed: &mut Editor, buffer: BufferId, view: ViewId, command: CommandId) -> bool {
    let Some(names) = store::read_cached(ed, SELECT_ON_MOVE_COMMANDS, buffer, view, |v| match v {
        Some(Value::List(names)) => Some(Rc::clone(names)),
        _ => None,
    }) else {
        return false;
    };
    let revision = ed.reg.commands.changes().get();
    if let Some(motions) = ed.ext.get::<Motions>()
        && motions.revision == revision
        && Rc::ptr_eq(&motions.names, &names)
    {
        return motions.ids.contains(&command);
    }
    let ids: FxHashSet<_> = names
        .iter()
        .filter_map(Value::as_str)
        .filter_map(|name| motion_id(ed, name))
        .collect();
    let listed = ids.contains(&command);
    ed.ext.insert(Motions { names, revision, ids });
    listed
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)
}
