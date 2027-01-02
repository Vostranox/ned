// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! List buffers can override their major mode's behaviour. Derived modes inherit the nearest
//! parent's behaviour by default.

pub mod align;
pub mod buffers;
pub mod editable;
pub mod files;
pub mod grammar;
pub mod header;
pub mod index;
pub mod line_targets;
pub mod locations;
pub mod locus;
pub mod look;
pub mod mouse;
pub mod provider;
pub mod table;
pub mod target;

use std::rc::Rc;

use ned_base::{BufferId, ModeId};
use rustc_hash::FxHashMap;
use smallvec::smallvec;

pub use self::editable::{CommitReport, EditPolicy, EditTarget, FieldEdit, FieldInput, FieldSpec};
pub use self::index::{
    FileRef, Item, ItemFlags, ItemIndex, ItemKind, ItemPayloads, ListBehavior, LocPos, LocusWords, Target,
    Visit,
};
use crate::editor::Editor;
use crate::face::{FaceSpec, palette_face};
use crate::registry::{RegisterError, Registrar};

pub const TARGET_FACE: &str = "locus-current";
pub const ARROW_FACE: &str = "list-locus-arrow";
pub const REJECTED_FACE: &str = "list-edit-rejected";

/// Updates the text of an installed row, keeping its item and the point in unchanged text.
pub fn update_row(
    cx: &mut crate::Cx<'_>,
    buf: BufferId,
    key: ned_base::ItemKey,
    text: &str,
) -> crate::CmdResult {
    use crate::edit::{Caps, Origin};
    let ed = cx.editor();
    ed.flush(buf);
    let buffer = ed
        .buffers
        .get(buf)
        .ok_or_else(|| crate::CmdError::user("The list was killed"))?;
    let row = buffer
        .items
        .range(key)
        .ok_or_else(|| crate::CmdError::user("The row was removed"))?;
    let old = buffer.text().slice(row.clone()).to_cow();
    let (at, insert) = crate::files::diff::changed_text(&old, text);
    if !at.is_empty() || !insert.is_empty() {
        cx.edit_with(buf, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
            .and_then(|mut tx| tx.replace(row.start + at.start..row.start + at.end, insert))
            .map_err(|err| crate::CmdError::user(err.to_string()))?;
        let ed = cx.editor();
        ed.flush(buf);
        if let Some(buffer) = ed.buffers.get_mut(buf) {
            buffer.items.set_range(key, row.start..row.start + text.len());
        }
    }
    Ok(())
}

#[derive(Default)]
struct ListModes(FxHashMap<ModeId, Rc<dyn ListBehavior>>);

pub fn define_behavior(reg: &mut Registrar<'_>, mode: ModeId, behavior: Rc<dyn ListBehavior>) {
    let modes = reg.editor().ext.get_or_default::<ListModes>();
    let previous = modes.0.insert(mode, behavior);
    reg.record(move |cx| {
        let modes = cx.editor().ext.get_or_default::<ListModes>();
        match previous {
            Some(previous) => modes.0.insert(mode, previous),
            None => modes.0.remove(&mode),
        };
    });
}

pub const RESULTS_MODE: &str = "results";
pub const RESULTS_KIND: &str = "results";

/// Default for results lists, including Lua lists and exported locations.
pub const LINES_BEHAVIOR: &str = "lines";
pub const HELP_BEHAVIOR: &str = "help";

#[derive(Default)]
struct NamedBehaviors(FxHashMap<&'static str, Rc<dyn ListBehavior>>);

pub fn define_named_behavior(reg: &mut Registrar<'_>, name: &'static str, behavior: Rc<dyn ListBehavior>) {
    let named = reg.editor().ext.get_or_default::<NamedBehaviors>();
    let previous = named.0.insert(name, behavior);
    reg.record(move |cx| {
        let named = cx.editor().ext.get_or_default::<NamedBehaviors>();
        match previous {
            Some(previous) => named.0.insert(name, previous),
            None => named.0.remove(name),
        };
    });
}

pub fn named_behavior(ed: &Editor, name: &str) -> Option<Rc<dyn ListBehavior>> {
    ed.ext.get::<NamedBehaviors>()?.0.get(name).map(Rc::clone)
}

pub fn behavior_of(ed: &Editor, buf: BufferId) -> Option<Rc<dyn ListBehavior>> {
    let buffer = ed.buffers.get(buf)?;
    if let Some(own) = &buffer.items.behavior {
        return Some(Rc::clone(own));
    }
    let modes = ed.ext.get::<ListModes>()?;
    let mut mode = Some(buffer.major);
    while let Some(m) = mode {
        if let Some(found) = modes.0.get(&m) {
            return Some(Rc::clone(found));
        }
        mode = ed.reg.modes.get(m).and_then(|d| d.parent);
    }
    None
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let region = reg.editor().reg.faces.id("region");
    reg.face(
        TARGET_FACE,
        FaceSpec {
            inherit: region.map_or_else(smallvec::SmallVec::new, |r| smallvec![r]),
            ..palette_face(None, Some("bg-highlight"))
        },
    );
    reg.face(ARROW_FACE, palette_face(Some("yellow"), None));
    if reg.editor().reg.faces.id(mouse::HOVER_FACE).is_none() {
        reg.face(mouse::HOVER_FACE, palette_face(None, Some("bg-highlight")));
    }
    reg.face(REJECTED_FACE, palette_face(Some("red"), Some("bg-red")));
    files::install(reg)?;
    table::install(reg)?;
    look::install(reg)
}
