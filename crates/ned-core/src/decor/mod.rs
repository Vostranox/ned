// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

pub mod icon;
pub mod lines;
pub mod preedit;
pub mod producers;
pub mod viewport;

pub use self::viewport::{Highlight, HighlightSink, InstalledDecorator, ViewCtx, ViewportDecorator};
use std::sync::Arc;

use ned_base::NamespaceId;
use ned_text::NamespaceRanks;

use crate::editor::Editor;
use crate::registry::{RegisterError, Registrar};

/// A Markdown preview prepared for a buffer's window. Run the returned job on the CPU pool.
#[derive(Clone, Copy)]
pub struct Markdown {
    /// A change to width or font invalidates existing fragments. Hidden buffers have no page.
    pub page: fn(&mut crate::Cx<'_>, ned_base::BufferId) -> Option<u64>,
    pub render: fn(&mut crate::Cx<'_>, ned_base::BufferId) -> (Option<u64>, RenderMarkdown),
}

/// Render one document or its unfinished suffix, with buffer-relative offsets starting at zero.
pub type RenderMarkdown = Box<dyn FnOnce(&str, &ned_base::CancelToken) -> Option<MarkdownBlock> + Send>;

/// Rendered text, including the spacing before it and a newline after it.
pub struct MarkdownBlock {
    /// What to put in the buffer.
    pub text: String,
    /// Faces, buttons and other marks over the rendered text.
    pub marks: Vec<ned_text::Decoration>,
    /// Includes the destinations and source mappings that can change under identical text.
    pub marks_key: u64,
    /// The last top-level block's starting source line and rendered byte offset.
    pub tail: (u32, usize),
}

/// Source of a code block and the runs copied verbatim onto one display row.
#[derive(Clone, Debug)]
pub struct CodeRow {
    pub block: Arc<str>,
    /// Byte range in the block and byte offset from the start of this row.
    pub parts: Vec<(std::ops::Range<usize>, usize)>,
}

/// New namespaces draw above earlier ones by default. On exhaustion the sentinel
/// `NamespaceId(u32::MAX)` holds nothing.
pub fn namespace(ed: &mut Editor, name: &str) -> NamespaceId {
    let namespaces = &mut ed.reg.namespaces;
    if let Some(id) = namespaces.id(name) {
        return id;
    }
    let rank = i32::try_from(namespaces.len()).unwrap_or(i32::MAX);
    namespaces
        .insert(Arc::from(name), rank)
        .unwrap_or(NamespaceId(u32::MAX))
}

#[derive(Default)]
struct Ranks(Option<NamespaceRanks>);

/// At equal priority, higher rank wins across all buffers. Later registration breaks ties.
pub fn set_rank(ed: &mut Editor, ns: NamespaceId, rank: i32) -> bool {
    let Some(slot) = ed.reg.namespaces.get_mut(ns) else {
        return false;
    };
    if *slot == rank {
        return true;
    }
    *slot = rank;
    let ranks: NamespaceRanks = ed.reg.namespaces.iter().map(|(_, rank)| *rank).collect();
    for (_, buffer) in ed.buffers.iter_mut() {
        buffer.derived().decor.set_ranks(Arc::clone(&ranks));
    }
    ed.ext.insert(Ranks(Some(ranks)));
    true
}

pub(crate) fn rank_new(ed: &mut Editor, b: ned_base::BufferId) {
    let Some(ranks) = ed.ext.get::<Ranks>().and_then(|r| r.0.clone()) else {
        return;
    };
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.derived().decor.set_ranks(ranks);
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    preedit::install(reg)
}
