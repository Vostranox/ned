// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Major mode aliases in the command prompt run through `ned_core::help::call_named`.

use std::sync::Arc;

use ned_core::Editor;
use ned_core::help::{self, HelpKind, HelpTarget};
use ned_core::list::index::Target;
use ned_core::prompt::annotation::Field;

use super::Candidate;

/// A mode alias must never shadow a command or bypass a filter that excludes `mode.set_major`.
pub(crate) fn mode_rows(ed: &Editor, commands: &[Candidate]) -> Vec<Candidate> {
    if !commands.iter().any(|c| &*c.text == help::SET_MAJOR) {
        return Vec::new();
    }
    ned_core::mode::editing_majors(ed)
        .into_iter()
        .map(|mode| (format!("{mode}-mode"), mode))
        .filter(|(name, _)| ed.reg.commands.id(name).is_none())
        .map(|(name, mode)| {
            let runs = Field::doc(format!("→ {} {mode}", help::SET_MAJOR));
            Candidate::new(name)
                .with_fields(Arc::from([runs]))
                .with_target(Target::Help(HelpTarget::new(HelpKind::Command, help::SET_MAJOR)))
                .as_alias()
        })
        .collect()
}
