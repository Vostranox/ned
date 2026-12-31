// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

pub mod conflicts;
pub mod describe;
pub mod header;
pub mod key_hints;
pub mod layer;
pub mod leader;
pub mod map;
pub mod places;
pub mod prefix_arg;
pub mod printable;
pub mod repeat;
pub mod resolve;
pub mod sets;
pub mod source;
#[cfg(test)]
mod testing;
pub mod transient;

pub use ned_display::{Key, KeySeq};

pub use self::layer::{LayerDef, LayerWhen};
pub use self::map::{Binding, CommandCall, KeyScript, Keymap, Predicate, Slot, SlotKey};
pub use self::repeat::{GroupDef, GroupId, Repeat};
pub use self::resolve::{KeyCtx, Lookup, LookupOpts, Resolution};
pub use self::transient::{Keep, Transient, TransientId, pop_transient, push_transient};
use crate::editor::Editor;
use crate::registry::{RegisterError, Registrar};

/// Keep engine state in one `Editor::ext` slot for a single lookup per key.
#[derive(Default)]
pub(crate) struct Engine {
    pub(crate) transients: transient::Transients,
    pub(crate) prefix: prefix_arg::PrefixState,
    pub(crate) maps: Option<layer::BuiltinMaps>,
}

impl Engine {
    pub(crate) fn of(ed: &Editor) -> Option<&Engine> {
        ed.ext.get()
    }

    pub(crate) fn of_mut(ed: &mut Editor) -> &mut Engine {
        ed.ext.get_or_default()
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Engine::of_mut(reg.editor());
    sets::install(reg)?;
    leader::install(reg)?;
    reg.background("keys.headers", header::refresh);
    key_hints::install(reg)
}
