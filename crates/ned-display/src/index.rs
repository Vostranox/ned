// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The buffer index: an O(1) rope clone of every buffer, updated each batch, even when redisplay is
//! skipped. ned-api and the UI's rescue copies can read it without waiting for the core.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ned_base::{BufferId, Version};
use ned_text::{Text, TextMeta};

#[derive(Clone, Debug)]
pub struct BufferSnap {
    pub id: BufferId,
    pub name: Arc<str>,
    /// Its file, as it was given.
    pub path: Option<Arc<Path>>,
    /// A second name for the buffer once the file has been read and symlinks resolved.
    pub canonical: Option<Arc<Path>>,
    /// The canonical paths its file had before (a link pointed elsewhere since): its text may be theirs.
    pub former: Vec<PathBuf>,
    /// Private files quoted in a fileless buffer must stay hidden from agents.
    pub quotes: Vec<PathBuf>,
    /// `text` may lag behind an external source such as a terminal.
    pub external: bool,
    /// While loading, `text` may contain only the start of the file.
    pub loading: bool,
    pub text: Text,
    /// Unsent scratch text while `text` can show history. An empty draft needs no rescue.
    pub draft: Option<Text>,
    pub version: Version,
    pub modified: bool,
    pub mode: Arc<str>,
    pub meta: TextMeta,
    /// On-disk settings while changes to `meta` await a save.
    pub file_meta: Option<TextMeta>,
}

/// Every buffer as of a batch, in creation order; unchanged entries are shared with the previous index.
#[derive(Clone, Debug, Default)]
pub struct BufferIndex {
    pub version: u64,
    pub entries: Box<[Arc<BufferSnap>]>,
}

impl BufferIndex {
    pub fn get(&self, id: BufferId) -> Option<&Arc<BufferSnap>> {
        self.entries.iter().find(|e| e.id == id)
    }

    pub fn by_name(&self, name: &str) -> Option<&Arc<BufferSnap>> {
        self.entries.iter().find(|e| &*e.name == name)
    }

    /// The buffers the rescue overlay writes, including changes to text settings alone.
    pub fn modified(&self) -> impl Iterator<Item = &Arc<BufferSnap>> {
        self.entries.iter().filter(|e| {
            e.draft
                .as_ref()
                .map_or(e.modified || e.file_meta.is_some(), |draft| !draft.is_empty())
        })
    }
}
