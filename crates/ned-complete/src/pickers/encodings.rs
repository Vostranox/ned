// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Accept unlisted WHATWG labels so `encoding::named` can resolve them.

use std::rc::Rc;

use ned_core::files::encoding::{self, REOPEN_PICKER, SAVE_PICKER};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{CmdError, Cx};

use crate::session::{self, PickerContext, PickerDef, SessionSpec};
use crate::source::fixed::StaticSource;
use crate::source::{Candidate, Category};

fn offering(prompt: &str, candidates: Vec<Candidate>) -> SessionSpec {
    SessionSpec {
        require_match: false,
        ..SessionSpec::new(
            prompt,
            Rc::new(StaticSource::new("encodings", Category::Text, candidates)),
        )
    }
}

fn labels(bom: bool) -> impl Iterator<Item = Candidate> {
    encoding::encodings(bom).into_iter().map(Candidate::new)
}

fn build_reopen(_cx: &mut Cx<'_>, _ctx: &PickerContext) -> Result<SessionSpec, CmdError> {
    Ok(offering("Reopen with encoding: ", labels(false).collect()))
}

fn build_save(_cx: &mut Cx<'_>, _ctx: &PickerContext) -> Result<SessionSpec, CmdError> {
    let line_endings = encoding::line_ending_choices()
        .map(|choice| Candidate::new(choice.name).with_fields(choice.annotation));
    Ok(offering(
        "Save with encoding: ",
        labels(true).chain(line_endings).collect(),
    ))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    session::define_picker(
        reg,
        PickerDef {
            name: REOPEN_PICKER.into(),
            build: Rc::new(build_reopen),
        },
    )?;
    session::define_picker(
        reg,
        PickerDef {
            name: SAVE_PICKER.into(),
            build: Rc::new(build_save),
        },
    )
}
