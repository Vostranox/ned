// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use ned_base::BufferId;
use ned_core::buffer::kind;
use ned_core::list::index::Target;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{CmdError, Cx, Editor};

use crate::session::{self, EmptyInput, PickerContext, PickerDef, SessionSpec, SortOrder};
use crate::source::fixed::StaticSource;
use crate::source::{Candidate, Category};
use ned_core::view::history::by_recency as recency;

pub const NAME: &str = "dirs";

const DIR_MODE: &str = "dir";

/// Only ordinary listings can be reused when opening a directory.
pub(super) fn listing_dir(ed: &Editor, id: BufferId) -> Option<&Path> {
    let b = ed.buffers.get(id)?;
    if *b.props.kind != *kind::DIR_LISTING {
        return None;
    }
    let dir_mode = ned_core::mode::named(ed, DIR_MODE)?;
    ned_core::mode::def::derived_p(&ed.reg.modes, b.major, dir_mode).then_some(&b.dir)
}

fn listing_dirs(ed: &Editor, ctx: &PickerContext) -> Vec<PathBuf> {
    let held = super::buffers::frame_of(ed, ctx.view).and_then(|f| ned_core::space::filter(ed, f));
    let mut seen = HashSet::new();
    let mut buffers = recency(ed, ctx.view);
    buffers.sort_by_key(|id| *id == ctx.buffer);
    buffers
        .into_iter()
        .filter(|id| held.is_none_or(|set| set.contains(id)))
        .filter_map(|id| listing_dir(ed, id))
        .filter(|dir| seen.insert(*dir))
        .map(Path::to_path_buf)
        .collect()
}

fn build(cx: &mut Cx<'_>, ctx: &PickerContext) -> Result<SessionSpec, CmdError> {
    let dirs = listing_dirs(cx.editor(), ctx);
    if dirs.is_empty() {
        return Err(CmdError::user("No directory history"));
    }
    let candidates = dirs
        .into_iter()
        .map(|dir| {
            let text = ned_platform::path::shown_dir(&dir);
            Candidate::new(text).with_target(Target::Dir(dir))
        })
        .collect();
    let source = StaticSource::new(NAME, Category::Directory, candidates);
    Ok(SessionSpec {
        sort: SortOrder::Store,
        require_match: true,
        empty_input: EmptyInput::First,
        history: Some(Arc::from(ned_core::prompt::history::FILES)),
        ..SessionSpec::new("Open directory: ", Rc::new(source))
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    session::define_picker(
        reg,
        PickerDef {
            name: Arc::from(NAME),
            build: Rc::new(build),
        },
    )
}
