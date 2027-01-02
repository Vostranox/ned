// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Map server ranges from the text last sent to the current text, including unsent edits.

use std::path::{Path, PathBuf};

use ned_base::{BufferId, CancelToken};
use ned_core::{AsyncCx, CmdError, Editor};
use ned_lsp::lsp_types::{self, request::Request};
use ned_lsp::{PositionEncoding, ServerHandle};
use ned_text::{Assoc, ChangeSet, Text};
use rustc_hash::FxHashMap;

use crate::attach::{self, Synced, lsp_error};

pub(crate) struct Asked(Vec<(BufferId, Synced)>);

impl Asked {
    /// The texts `server` has now: taken in the turn that asks it.
    pub(crate) fn of(ed: &Editor, server: &ServerHandle) -> Asked {
        let texts = attach::documents_of(ed, server.id())
            .filter(|(_, _, text)| text.is_open(server))
            .map(|(b, _, text)| (b, text.clone()));
        Asked(texts.collect())
    }

    pub(crate) fn moves(&self, ed: &mut Editor) -> Moves {
        let mut moves = Moves::default();
        for (b, sent) in &self.0 {
            ed.flush(*b);
            let Some(buffer) = ed
                .buffers
                .get(*b)
                .filter(|buffer| Some(buffer.version()) != sent.buffer_version())
            else {
                continue;
            };
            let Some(file) = &buffer.file else {
                continue;
            };
            let moved = sent
                .buffer_version()
                .and_then(|version| buffer.changes().since(version))
                .map(|changes| Move {
                    before: sent.text.clone(),
                    changes,
                    now: buffer.text().clone(),
                });
            for path in file.canonical.iter().chain([&file.path]) {
                moves.0.insert(path.clone(), moved.clone());
            }
        }
        moves
    }
}

#[derive(Clone)]
struct Move {
    before: Text,
    changes: ChangeSet,
    now: Text,
}

/// An absent key leaves ranges unchanged. `None` means the change log no longer covers the edits.
#[derive(Clone, Default)]
pub(crate) struct Moves(FxHashMap<PathBuf, Option<Move>>);

impl Moves {
    pub(crate) fn range(
        &self,
        path: &Path,
        encoding: PositionEncoding,
        range: lsp_types::Range,
    ) -> Option<lsp_types::Range> {
        let Some(moved) = self.0.get(path) else {
            return Some(range);
        };
        let moved = moved.as_ref()?;
        let at = encoding.byte_range(&moved.before, range);
        let start = moved.changes.map(at.start, Assoc::After);
        let end = moved.changes.map(at.end, Assoc::Before).max(start);
        Some(encoding.range(&moved.now, start..end))
    }
}

pub(crate) async fn ask<R: Request>(
    core: &AsyncCx,
    server: &ServerHandle,
    params: R::Params,
    cancel: &CancelToken,
) -> Result<(R::Result, Asked), CmdError> {
    let asked = core.read(|r| Asked::of(r.editor(), server))?;
    let answer = server.request::<R>(params, cancel).await;
    Ok((answer.map_err(|err| lsp_error(&err))?, asked))
}
