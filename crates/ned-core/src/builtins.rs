// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Register built-ins first so mode and state IDs start at zero and `FaceId(i)` matches `StyleId(i)`.

use std::sync::Arc;

use smallvec::SmallVec;

use crate::buffer::lifecycle::{DEFAULT_STATE, PLAIN};
use crate::keymap::places::{self, Holder};
use crate::keymap::resolve::GLOBAL_MAP;
use crate::modal::state::{StateDef, StateKind};
use crate::mode::def::{Detect, ModeDef, ModeKind};
use crate::redisplay::publish::base_faces;
use crate::registry::{RegisterError, Registrar};

pub const PLAIN_MODE: &str = "plain";

pub const MODELESS: &str = "modeless";

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let unit = reg.unit();
    let mode_map = reg.keymap(PLAIN_MODE);
    let state_map = reg.keymap(MODELESS);
    if reg.editor().reg.modes.is_empty() {
        places::claim(reg, PLAIN_MODE, Holder::Mode)?;
        let mode = ModeDef {
            id: PLAIN,
            name: Arc::from(PLAIN_MODE),
            kind: ModeKind::Major,
            parent: None,
            extra_parents: SmallVec::new(),
            lighter: None,
            keymap: mode_map,
            options: Vec::new(),
            detect: Detect::default(),
            language: None,
            initial_state: None,
            setup: None,
            teardown: None,
            globalize: None,
            owner: unit,
            doc: Arc::from("The basic major mode: no language, no special keys."),
        };
        insert_first(reg.editor().reg.modes.insert(Arc::from(PLAIN_MODE), mode), PLAIN)?;
    }
    if reg.editor().reg.states.is_empty() {
        places::claim(reg, MODELESS, Holder::State)?;
        let state = StateDef {
            id: DEFAULT_STATE,
            name: Arc::from(MODELESS),
            place: Arc::from(MODELESS),
            keymap: state_map,
            kind: StateKind::Insert,
            cursor: None,
            indicator: None,
            ime: true,
            on_enter: None,
            on_exit: None,
        };
        let states = &mut reg.editor().reg.states;
        insert_first(states.insert(Arc::from(MODELESS), state), DEFAULT_STATE)?;
    }
    let ed = reg.editor();
    if ed.reg.faces.is_empty() {
        for (name, spec) in base_faces() {
            ed.reg.faces.insert(Arc::from(name), spec);
        }
    }
    reg.keymap(GLOBAL_MAP);
    Ok(())
}

fn insert_first<I: PartialEq + Copy + std::fmt::Debug>(got: Option<I>, want: I) -> Result<(), RegisterError> {
    match got {
        Some(id) if id == want => Ok(()),
        _ => Err(RegisterError::Invalid(Arc::from(format!(
            "built-in definition did not get id {want:?}"
        )))),
    }
}
