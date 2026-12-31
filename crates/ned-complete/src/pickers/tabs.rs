// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Accept unmatched names so `tab.switch` can open a new tab.

use std::rc::Rc;
use std::sync::Arc;

use ned_base::FrameId;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::view::{ops, tab};
use ned_core::{CmdError, Cx, Editor};

use crate::session::{self, EmptyInput, PickerContext, PickerDef, SessionSpec, SortOrder};
use crate::source::fixed::StaticSource;
use crate::source::{Candidate, Category};

pub const NAMES: &str = "tab-names";

fn build_names(cx: &mut Cx<'_>, ctx: &PickerContext) -> Result<SessionSpec, CmdError> {
    let ed = cx.editor();
    let frame = ops::locate(ed, ctx.view)
        .map(|at| at.frame)
        .ok_or_else(|| CmdError::user("The window's frame is gone"))?;
    let candidates: Vec<Candidate> = tab::switch_choices(ed, frame)
        .into_iter()
        .map(|(i, name)| match shown_buffers(ed, frame, i) {
            Some(shown) => Candidate::new(name).with_annotation(shown),
            None => Candidate::new(name),
        })
        .collect();
    Ok(SessionSpec {
        // Keep the source's recency order. Frecency sorting can put short names first.
        sort: SortOrder::Store,
        empty_input: EmptyInput::First,
        ..SessionSpec::new(
            "Switch tab: ",
            Rc::new(StaticSource::new("tabs", Category::Text, candidates)),
        )
    })
}

fn shown_buffers(ed: &Editor, frame: FrameId, index: usize) -> Option<String> {
    let tab = ed.frames.get(frame)?.tabs.get(index)?;
    let mut names: Vec<&str> = Vec::new();
    for view in tab.root.views() {
        let name = ed
            .views
            .get(view)
            .and_then(|v| ed.buffers.get(v.buffer))
            .map(|b| &**b.name());
        if let Some(name) = name.filter(|n| !names.contains(n)) {
            names.push(name);
        }
    }
    (!names.is_empty()).then(|| names.join(", "))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    session::define_picker(
        reg,
        PickerDef {
            name: Arc::from(NAMES),
            build: Rc::new(build_names),
        },
    )
}
