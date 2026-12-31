// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BatchLimits, BufferId, Deferred, ViewId};
use ned_core::list::index::{FileRef, LocPos, Target};
use ned_core::prompt::Asker;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, Editor};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use super::abbreviate;
use crate::session::{self, Choice, SessionSpec, SortOrder};
use crate::source::inproc::InProcSource;
use crate::source::{Candidate, CandidateBatch, Category};

ned_core::declare_options! {
    /// How several definitions or references show: `picker`, a picker of `FILE:LINE: TEXT` grouped by file
    /// that previews each as you move, or `buffer`, the `xref` list. A single result is jumped
    /// to either way.
    pub SHOW: SymbolShow = "symbol.show", default SymbolShow::Picker, scopes GLOBAL, flags PERSIST,
        example SymbolShow::Buffer;
}

ned_core::option_enum! {
    /// How several definitions or references show (`symbol.show`).
    pub enum SymbolShow {
        /// In a picker that previews them.
        Picker = "picker",
        /// In the `xref` list.
        Buffer = "buffer",
    }
}

const HISTORY: &str = "references";

#[derive(Clone, Debug)]
pub struct ReferenceEntry {
    pub target: Target,
    /// Empty pending a read, or the symbol name if the indexed file is unavailable.
    pub summary: Arc<str>,
    /// Byte ranges in `summary`.
    pub matched: SmallVec<[std::ops::Range<u32>; 2]>,
}

pub fn shows_picker(ed: &Editor) -> bool {
    ned_core::option::opt(ed, SHOW, BufferId::default(), ViewId::default()) == SymbolShow::Picker
}

fn place(target: &Target, dir: &Path, names: &FxHashMap<BufferId, Arc<str>>) -> (Arc<str>, u32) {
    let line = match target {
        Target::Location {
            at: LocPos::LineCol { line, .. } | LocPos::Server { line, .. },
            ..
        } => *line,
        _ => 0,
    };
    let file: Arc<str> = match target {
        Target::Location {
            file: FileRef::Path(path),
            ..
        }
        | Target::Dir(path) => match path.strip_prefix(dir) {
            Ok(rel) => Arc::from(ned_platform::path::shown(rel)),
            Err(_) => Arc::from(abbreviate(path)),
        },
        Target::Location {
            file: FileRef::Buffer(buffer),
            ..
        } => names.get(buffer).cloned().unwrap_or_else(|| Arc::from("?")),
        _ => Arc::from("?"),
    };
    (file, line)
}

/// Buffer names used when formatting references off the editor thread.
pub fn buffer_names(ed: &Editor) -> FxHashMap<BufferId, Arc<str>> {
    ed.buffers
        .iter()
        .map(|(id, b)| (id, Arc::clone(b.name())))
        .collect()
}

pub fn candidate(entry: &ReferenceEntry, dir: &Path, names: &FxHashMap<BufferId, Arc<str>>) -> Candidate {
    let (file, line) = place(&entry.target, dir, names);
    let mut text = if line > 0 {
        format!("{file}:{line}: ")
    } else {
        format!("{file}: ")
    };
    let at = u32::try_from(text.len()).unwrap_or(u32::MAX);
    text.push_str(&entry.summary);
    let highlights = entry
        .matched
        .iter()
        .map(|m| at.saturating_add(m.start)..at.saturating_add(m.end))
        .collect();
    Candidate::new(text)
        .with_group(file)
        .with_target(entry.target.clone())
        .with_highlights(highlights)
}

/// Returns `None` for unmatched input and `CmdError::User` for an empty list.
pub async fn pick(
    core: &AsyncCx,
    asker: Asker,
    prompt: &str,
    dir: &Path,
    entries: Deferred<Vec<ReferenceEntry>>,
) -> Result<Option<Target>, CmdError> {
    if entries.is_empty() {
        return Err(CmdError::user("No definitions or references"));
    }
    let names = core.read(|r| buffer_names(r.editor()))?;
    let root = dir.to_owned();
    let source = InProcSource::new(
        "references",
        Category::Location,
        Arc::new(move |req, sink| {
            for chunk in entries.chunks(BatchLimits::ITEMS.max_weight) {
                if req.cancel.is_cancelled() {
                    break;
                }
                let batch = chunk
                    .iter()
                    .map(|entry| candidate(entry, &root, &names))
                    .collect();
                if sink.push_blocking(CandidateBatch(batch)).is_err() {
                    break;
                }
            }
        }),
        false,
    );
    pick_source(core, asker, prompt, dir, Rc::new(source)).await
}

pub async fn pick_source(
    core: &AsyncCx,
    asker: Asker,
    prompt: &str,
    dir: &Path,
    source: Rc<dyn crate::source::Source>,
) -> Result<Option<Target>, CmdError> {
    let spec = SessionSpec {
        sort: SortOrder::Groups,
        require_match: true,
        history: Some(Arc::from(HISTORY)),
        dir: Some(dir.to_path_buf()),
        ..SessionSpec::new(prompt, source)
    };
    Ok(match session::pick(core, asker, spec).await? {
        Choice::Candidate(chosen) => chosen.target,
        Choice::Input(_) => None,
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)
}
